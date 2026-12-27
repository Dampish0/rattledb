"""Columns that ADD COLUMN gives a table without writing its rows, against a model and kills.

    python3 -B tests/crash/columns.py [ROUNDS] [SECONDS]

RATTLED names the server. Each session owns a table. Its transactions add, drop, change and index
columns and write rows, and some roll back in whole or to a savepoint. The table must always read
like the model, by a scan and by its indexes. After each kill it must be as the last answered COMMIT
left it, or as one that got no answer would have.
"""
from concurrent.futures import ThreadPoolExecutor
import copy
import os
import random
import shutil
import sys
import tempfile
import time

import reopen

SESSIONS = 6
# A type, its default as SQL, and the value that a row then shows. The last ones are computed per
# row, too long for the definition, or of a type that needs it: these write the rows.
KINDS = [("int", None, None), ("int", "7", "7"), ("text", "'abc'", "abc"), ("text", None, None), ("numeric(6,2)", "1.239", "1.24"),
         ("int[]", "'{1,2}'", "{1,2}"), ("bigint", "2 + 3", "5"), ("jsonb", "'{\"a\": 1}'", '{"a": 1}'), ("varchar(9)", "'v' || 1", "v1"),
         ("int", "7 + (random() * 0)::int", "7"), ("text", "repeat('y', 3000)", "y" * 3000), ("mood", "'ok'", "ok")]


class Gone(Exception):
    pass


def ask(conn, sql):
    try:
        results = conn.query(sql).results
    except (OSError, reopen.pgclient.ProtocolError) as e:
        raise Gone(str(e))
    for r in results:
        if r.error:
            if r.error["C"].startswith("57P"):
                raise Gone(r.error["M"])
            raise AssertionError((sql[:300], r.error))
    return results[-1].rows


class Table:
    def __init__(self, me, rng):
        self.name, self.rng = f"t{me}", rng
        self.columns, self.rows, self.indexed = {}, {}, set()
        self.next = self.made = 1

    def step(self):
        """Change the model; the SQL that does the same."""
        rng, t = self.rng, self.name
        what = rng.choices(["add", "drop", "type", "index", "insert", "update", "delete", "rename", "vacuum"], [6, 1, 1, 2, 5, 5, 2, 1, 0])[0]
        if what == "add" and len(self.columns) < 12:
            made = []
            for _ in range(rng.choice([1, 1, 2, 3])):
                kind, default, shown = rng.choice(KINDS)
                name = f"c{self.made}"
                self.made += 1
                self.columns[name] = (kind, default, shown)
                for row in self.rows.values():
                    row[name] = shown
                must = " not null" if default and rng.random() < .3 else ""
                made.append(f"add {name} {kind}{must}" + (f" default {default}" if default else ""))
            return f"alter table {t} " + ", ".join(made)
        if what == "insert" or not self.rows or not self.columns:
            n = rng.choice([1, 3, 40])
            sql = f"insert into {t} (id) select g from generate_series({self.next}, {self.next + n - 1}) g"
            for _ in range(n):
                self.rows[self.next] = {c: shown for c, (_, _, shown) in self.columns.items()}
                self.next += 1
            return sql
        name = rng.choice(list(self.columns))
        kind, default, shown = self.columns[name]
        low = rng.randrange(1, self.next)
        some = [i for i in self.rows if low <= i < low + 9]
        if what == "drop":
            del self.columns[name]
            self.indexed.discard(name)
            for row in self.rows.values():
                del row[name]
            return f"alter table {t} drop {name}"
        if what == "type" and kind == "int":
            self.columns[name] = ("text", default and f"({default})::text", shown)
            return (f"alter table {t} alter {name} drop default, alter {name} type text"
                    + (f", alter {name} set default ({default})::text" if default else ""))
        if what == "index" and kind not in ("jsonb", "int[]") and shown != "y" * 3000 and name not in self.indexed:
            self.indexed.add(name)
            return f"create index on {t} ({name})"
        if what == "rename":
            new = f"c{self.made}"
            self.made += 1
            self.columns = {new if c == name else c: v for c, v in self.columns.items()}
            for i, row in self.rows.items():
                self.rows[i] = {new if c == name else c: v for c, v in row.items()}
            if name in self.indexed:
                self.indexed = self.indexed - {name} | {new}
            return f"alter table {t} rename {name} to {new}"
        if what == "delete":
            for i in some:
                del self.rows[i]
            return f"delete from {t} where id between {low} and {low + 8}"
        if kind in ("text", "int"):
            for i in some:
                self.rows[i][name] = "42"
            return f"update {t} set {name} = '42' where id between {low} and {low + 8}"
        for i in some:
            self.rows[i + self.next] = self.rows.pop(i)
        sql = f"update {t} set id = id + {self.next} where id between {low} and {low + 8}"
        self.next = max(self.rows, default=self.next) + 1
        return sql

    def differs(self, conn):
        """What the server shows otherwise, by a scan and by an index."""
        names = list(self.columns)
        # A new name alone shows in no value.
        shown = [r[0] for r in ask(conn, f"select attname from pg_attribute where attrelid = '{self.name}'::regclass and attnum > 0 and not attisdropped order by attnum")]
        if shown != ["id"] + names:
            return f"{self.name}: columns {shown} for {names}"
        want = [[str(i)] + [self.rows[i][c] for c in names] for i in sorted(self.rows)]
        got = [list(r) for r in ask(conn, f"select * from {self.name} order by id")]
        if got != want:
            wrong = [(a, b) for a, b in zip(got, want) if a != b][:2]
            return f"{self.name}: {len(got)} rows for {len(want)}, {str(wrong)[:600]}"
        for name in sorted(self.indexed)[:2]:
            for value in {self.columns[name][2], "42"} - {None}:
                kept = [i for i in sorted(self.rows) if self.rows[i][name] == value]
                if self.columns[name][0] == "mood" and value != "ok" or self.columns[name][0].startswith(("numeric", "bigint")) and not value[0].isdigit():
                    continue
                rows = ask(conn, f"set enable_seqscan = off; select id from {self.name} where {name} = '{value}' order by id")
                if [int(r[0]) for r in rows] != kept:
                    return f"{self.name}.{name} = {value}: {len(rows)} rows by index for {len(kept)}"
        return None


def work(server, table, seconds):
    """Transactions until the server is gone: how many, the table as it was committed, and as it may be."""
    end, done, maybe = time.time() + seconds + 30, 0, table
    try:
        with server.connect() as conn:
            while time.time() < end:
                new = copy.deepcopy(table)
                ask(conn, "begin")
                for _ in range(new.rng.choice([1, 1, 2, 5])):
                    if new.rng.random() < .2:
                        kept = copy.deepcopy(new)
                        ask(conn, "savepoint s")
                        ask(conn, new.step())
                        ask(conn, "rollback to s")
                        kept.rng, kept.made = new.rng, new.made
                        new = kept
                    ask(conn, new.step())
                if new.rng.random() < .3:
                    wrong = new.differs(conn)
                    assert not wrong, "in the transaction: " + wrong
                if new.rng.random() < .2:
                    ask(conn, "rollback")
                    table.rng = new.rng
                else:
                    maybe = new
                    ask(conn, "commit")
                    table, done = new, done + 1
                if table.rng.random() < .1:
                    wrong = table.differs(conn)
                    assert not wrong, wrong
                if table.rng.random() < .05:
                    ask(conn, table.rng.choice(["vacuum ", "analyze ", "vacuum full ", "reindex table "]) + table.name)
    except (Gone, ConnectionError, OSError):
        pass
    return done, table, maybe


def main(rounds=6, seconds=4):
    seed = int(os.environ.get("RATTLEDB_SEED", random.randrange(1 << 30)))
    print("seed", seed, flush=True)
    folder = tempfile.mkdtemp(prefix="columns.", dir=os.environ.get("TEST_TMPDIR"))
    server = reopen.Server(folder + "/data")
    tables = [Table(n, random.Random(seed + n)) for n in range(SESSIONS)]
    try:
        with server.connect() as conn:
            ask(conn, "create type mood as enum ('sad', 'ok')")
            for t in tables:
                ask(conn, f"create table {t.name} (id int primary key)")
        for i in range(rounds):
            with ThreadPoolExecutor(SESSIONS) as pool:
                jobs = [pool.submit(work, server, t, seconds) for t in tables]
                time.sleep(seconds * random.uniform(.5, 1.5))
                early = [j for j in jobs if j.done()]
                server.stop()
                results = [j.result() for j in jobs]
            assert not early, f"a session ended before the kill; {server.said()}"
            server.start()
            with server.connect() as conn:
                for n, (_, old, new) in enumerate(results):
                    wrong = old.differs(conn)
                    if wrong and new is not old:
                        wrong, old = new.differs(conn), new
                    assert not wrong, f"round {i + 1}: {wrong}"
                    tables[n] = old
            print(f"round {i + 1}: {sum(r[0] for r in results)} commits, {sum(len(t.columns) for t in tables)} columns, "
                  f"{sum(len(t.rows) for t in tables)} rows, all as they should be", flush=True)
        print("ok columns")
    finally:
        server.stop()
        shutil.rmtree(folder, ignore_errors=True)


if __name__ == "__main__":
    main(*map(int, sys.argv[1:]))
