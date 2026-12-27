"""Changes to whole pages (loads, removals, TRUNCATE, rewrites, VACUUM) beside each other survive a kill.

    python3 -B tests/crash/pages.py [ROUNDS] [SECONDS] [SEED]

RATTLED names the server. Each table has one session that changes it at random and knows what it must hold,
while others vacuum, analyze, reindex and write checkpoints. The server is killed, starts again on the same
data, and every table and index must hold all that was answered and nothing that wasn't finished.

    python3 -B tests/crash/pages.py standby [ROUNDS] [SECONDS] [SEED]

The same changes with a standby, which is killed now and then. It must end up with the same tables and indexes.
"""
import os
import random
import shutil
import subprocess
import sys
import tempfile
import threading
import time

import reopen
from group import Gone, ask

TABLES = 5
RETRY = ("40001", "40P01")


def text(i, turn):
    return f"{(i * 31 + turn) % 97:02d}" * (1 + (i + turn) % 23 * (8 if i % 50 == 0 else 1))


class Table:
    """What the table holds: committed rows, and those of the open transaction."""

    def __init__(self, n, seed):
        self.name, self.rng = f"t{n}", random.Random(seed)
        self.rows, self.next, self.turn, self.indexes = {}, 1, 0, 0
        self.unsure = None  # what it holds if the commit without an answer happened

    def create(self, conn):
        keys = ["id int primary key", "id int", "id bigint unique"][self.rng.randrange(3)]
        ask(conn, f"create table {self.name}({keys}, a int, b text)")
        for column in ("a", "b", "a, id"):
            if self.rng.random() < .5:
                ask(conn, f"create index on {self.name}({column})")

    def load(self, conn, rows, n):
        first, self.next = self.next, self.next + n
        new = {i: (i * 7 % 1000 if i % 11 else None, text(i, self.turn)) for i in range(first, first + n)}
        if self.rng.random() < .6:
            conn._send(b"Q", f"copy {self.name} from stdin\0".encode())
            try:
                kind, body = conn._read_message()
                assert kind == "G", (kind, body)
                conn._send(b"d", "".join(f"{i}\t{chr(92) + 'N' if a is None else a}\t{b}\n" for i, (a, b) in new.items()).encode())
                conn._send(b"c", b"")
                while (kind := conn._read_message()[0]) != "Z":
                    assert kind in "CN", kind
            except (OSError, reopen.pgclient.ProtocolError) as e:
                raise Gone(str(e))
        else:
            values = ",".join(f"({i},{'null' if a is None else a},'{b}')" for i, (a, b) in new.items())
            ask(conn, f"insert into {self.name} values {values}")
        rows.update(new)

    def change(self, conn, rows):
        """One random statement, on the server and in `rows`."""
        rng, t = self.rng, self.name
        self.turn += 1
        what = rng.choices(["load", "few", "update", "delete", "every", "all", "truncate", "type", "index", "drop"],
                           [5, 4, 4, 4, 3, 1, 2, 1, 1, 1])[0]
        if what in ("load", "few") or not rows:
            if len(rows) < 30000:
                self.load(conn, rows, rng.randint(1000, 6000) if what == "load" else rng.randint(1, 60))
        elif what == "update":
            low = rng.choice(list(rows)); high = low + rng.choice([0, 5, 700, 5000])
            ask(conn, f"update {t} set a = coalesce(a, 0) + 1, b = b || 'u' where id between {low} and {high}")
            for i in [i for i in rows if low <= i <= high]:
                rows[i] = ((rows[i][0] or 0) + 1, rows[i][1] + "u")
        elif what in ("delete", "every", "all"):
            low = rng.choice(list(rows)); high = low + rng.choice([0, 30, 2000, 9000]); m = rng.randint(2, 9)
            where, gone = {"delete": (f"id between {low} and {high}", lambda i: low <= i <= high),
                           "every": (f"id % {m} = 0", lambda i: i % m == 0), "all": ("true", lambda i: True)}[what]
            ask(conn, f"delete from {t} where {where}")
            for i in [i for i in rows if gone(i)]:
                del rows[i]
        elif what == "truncate":
            ask(conn, f"truncate {t}")
            rows.clear()
        elif what == "type":
            ask(conn, f"alter table {t} alter a type {rng.choice(['bigint', 'int', 'numeric'])}")
        elif what == "index" and self.indexes < 3:
            self.indexes += 1
            ask(conn, f"create index {t}x{self.turn} on {t}({rng.choice(['a', 'b', 'id'])})")
        elif what == "drop":
            found = ask(conn, f"select indexname from pg_indexes where tablename = '{t}' and indexname like '{t}x%' limit 1")
            if found:
                self.indexes -= 1
                ask(conn, f"drop index {found[0][0]}")

    def step(self, conn):
        """One transaction. `rows` changes only once its end was answered."""
        rng, rows = self.rng, dict(self.rows)
        if rng.random() < .4:
            try:
                self.change(conn, rows)
            except Gone:
                # The one statement may be there or not.
                self.unsure = "any"
                raise
            self.rows, self.unsure = rows, None
            return
        ask(conn, "begin")
        for _ in range(rng.randint(1, 4)):
            if rng.random() < .3:
                ask(conn, "savepoint s")
                kept, count = dict(rows), self.indexes
                self.change(conn, rows)
                if rng.random() < .6:
                    ask(conn, "rollback to s")
                    rows, self.indexes = kept, count
                else:
                    ask(conn, "release s")
            else:
                self.change(conn, rows)
        if rng.random() < .25:
            ask(conn, "rollback")
            self.indexes = int(ask(conn, f"select count(*) from pg_indexes where tablename = '{self.name}' and indexname like '{self.name}x%'")[0][0])
            return
        self.unsure = rows
        ask(conn, "commit")
        self.rows, self.unsure = rows, None

    def held(self, conn, why):
        """Reads the table by its rows and by each index, which must agree, and compares."""
        t = self.name
        ask(conn, "set enable_indexscan = off; set enable_bitmapscan = off; set enable_indexonlyscan = off; set enable_seqscan = on")
        found = {int(i): (None if a is None else int(a), b) for i, a, b in ask(conn, f"select id, a, b from {t}")}
        assert int(ask(conn, f"select count(*) from {t}")[0][0]) == len(found), f"{why}: {t} holds rows twice"
        ask(conn, "set enable_seqscan = off; set enable_indexscan = on; set enable_bitmapscan = on; set enable_indexonlyscan = on")
        for name, columns in ask(conn, f"select indexname, substring(indexdef from '\\((.*)\\)') from pg_indexes where tablename = '{t}'"):
            column = columns.split(",")[0]
            at = {"id": lambda i, r: i, "a": lambda i, r: r[0], "b": lambda i, r: r[1]}[column]
            low = {"id": "0", "a": "0", "b": "''"}[column]
            rows = ask(conn, f"select id from {t} where {column} >= {low}")
            want = sorted(i for i, r in found.items() if at(i, r) is not None)
            assert sorted(int(r[0]) for r in rows) == want, f"{why}: {name} finds {len(rows)} rows of {len(want)}"
            for i in self.rng.sample(sorted(found), min(4, len(found))):
                value = at(i, found[i])
                if value is not None:
                    value = "'%s'" % value if column == "b" else value
                    ids = [int(r[0]) for r in ask(conn, f"select id from {t} where {column} = {value}")]
                    assert i in ids, f"{why}: {name} does not find {i}"
        if self.unsure == "any":  # one statement on its own: whole or not at all
            same = found == self.rows or self.whole(found)
        else:
            same = found == self.rows or (self.unsure is not None and found == self.unsure)
        if not same:
            lost, more = [i for i in self.rows if i not in found], [i for i in found if i not in self.rows]
            other = [i for i in found if i in self.rows and found[i] != self.rows[i]]
            raise AssertionError(f"{why}: {t} lost {len(lost)} {lost[:3]}, has {len(more)} more {more[:3]}, other values {other[:3]}, of {len(self.rows)}")
        self.rows, self.unsure = found, None
        self.indexes = int(ask(conn, f"select count(*) from pg_indexes where tablename = '{t}' and indexname like '{t}x%'")[0][0])

    def whole(self, found):
        """Is `found` what one statement makes of `rows`? Rows only came, only went, or only changed."""
        came, went = found.keys() - self.rows.keys(), self.rows.keys() - found.keys()
        changed = [i for i in found.keys() & self.rows.keys() if found[i] != self.rows[i]]
        if came:
            return not went and not changed and sorted(came) == list(range(min(came), self.next))
        if went:
            low, high = min(went), max(went)
            left = [i for i in found if low <= i <= high]
            return not changed and (not left or any(all(i % m == 0 for i in went) and not any(i % m == 0 for i in found) for m in range(2, 10)))
        inside = [i for i in found if changed and min(changed) <= i <= max(changed)]
        return len(inside) == len(changed) and all(found[i] == ((self.rows[i][0] or 0) + 1, self.rows[i][1] + "u") for i in changed)


def tend(conn, rng):
    t = f"t{rng.randrange(TABLES)}"
    ask(conn, rng.choice([f"vacuum {t}", f"vacuum {t}", f"vacuum analyze {t}", "vacuum", f"vacuum full {t}", f"analyze {t}",
                          f"reindex table {t}", "checkpoint"]), RETRY)
    time.sleep(rng.random() * .1)


def standby(rounds=3, seconds=6, seed=None):
    seed = seed or int(os.environ.get("RATTLEDB_SEED") or random.randrange(1 << 30))
    rng = random.Random(seed)
    print("seed", seed, flush=True)
    folder = tempfile.mkdtemp(prefix="pages.", dir=os.environ.get("TEST_TMPDIR"))
    server, second = reopen.Server(folder + "/data"), None
    tables = [Table(n, rng.random()) for n in range(TABLES)]
    try:
        with server.connect() as conn:
            for t in tables:
                t.create(conn)
            ask(conn, "select pg_create_physical_replication_slot('copy')")
        from_ = ["--from", f"127.0.0.1:{server.port}", "--data", folder + "/copy"]
        subprocess.run([reopen.BINARY, "basebackup", *from_], check=True, capture_output=True, timeout=60)
        upstream = server.port

        class Second(reopen.Server):
            def options(self):
                return ["--standby-of", f"127.0.0.1:{upstream}", "--slot", "copy"]

        second = Second(folder + "/copy")
        for i in range(rounds):
            wrong, count, end = [], [0], threading.Event()

            def run(step, me):
                try:
                    with server.connect() as conn:
                        while not end.is_set():
                            step(conn)
                            count[0] += 1
                except Exception as e:
                    wrong.append(f"{me}: {type(e).__name__} {str(e)[:600]}")

            keeper = random.Random(rng.random())
            work = [threading.Thread(target=run, args=(t.step, t.name), daemon=True) for t in tables] \
                + [threading.Thread(target=run, args=(lambda c: tend(c, keeper), "tend"), daemon=True)]
            for w in work:
                w.start()
            for _ in range(rng.randint(0, 2)):
                time.sleep(seconds / 3)
                second.stop()
                second.start()
            time.sleep(seconds / 3)
            end.set()
            for w in work:
                w.join(60)
            assert not wrong, wrong
            with server.connect() as conn, second.connect() as copy:
                until = time.time() + 60
                lsn = ask(conn, "select pg_current_wal_lsn()")[0][0]
                while ask(copy, f"select coalesce(pg_last_wal_replay_lsn() >= '{lsn}', false)")[0][0] != "t":
                    assert time.time() < until, f"the standby stays behind: {second.said()}"
                    time.sleep(.02)
                for t in tables:
                    t.held(copy, f"round {i + 1}, standby")
                    t.held(conn, f"round {i + 1}, primary")
            print(f"round {i + 1}: {count[0]} steps, rows {[len(t.rows) for t in tables]}", flush=True)
        print("ok pages standby")
    finally:
        server.stop()
        if second:
            second.stop()
        shutil.rmtree(folder, ignore_errors=True)


def main(rounds=3, seconds=6, seed=None):
    seed = seed or int(os.environ.get("RATTLEDB_SEED") or random.randrange(1 << 30))
    rng = random.Random(seed)
    print("seed", seed, flush=True)
    folder = tempfile.mkdtemp(prefix="pages.", dir=os.environ.get("TEST_TMPDIR"))
    server = reopen.Server(folder + "/data")
    tables = [Table(n, rng.random()) for n in range(TABLES)]
    try:
        with server.connect() as conn:
            for t in tables:
                t.create(conn)
        for i in range(rounds):
            wrong, count = [], [0]

            def run(step, me):
                try:
                    with server.connect() as conn:
                        while True:
                            step(conn)
                            count[0] += 1
                except (Gone, OSError, RuntimeError, reopen.pgclient.ProtocolError):
                    pass
                except Exception as e:
                    wrong.append(f"{me}: {type(e).__name__} {str(e)[:600]}")

            keepers = [random.Random(rng.random()) for _ in range(2)]
            work = [threading.Thread(target=run, args=(t.step, t.name), daemon=True) for t in tables] \
                + [threading.Thread(target=run, args=(lambda c, r=r: tend(c, r), "tend"), daemon=True) for r in keepers]
            for w in work:
                w.start()
            time.sleep(seconds * rng.uniform(.5, 1.5))
            server.stop()
            for w in work:
                w.join(60)
            assert not wrong, wrong
            server.start()
            with server.connect() as conn:
                for t in tables:
                    t.held(conn, f"round {i + 1}")
            print(f"round {i + 1}: {count[0]} steps, rows {[len(t.rows) for t in tables]}", flush=True)
        print("ok pages")
    finally:
        server.stop()
        shutil.rmtree(folder, ignore_errors=True)


if __name__ == "__main__":
    if sys.argv[1:2] == ["standby"]:
        standby(*map(int, sys.argv[2:]))
    else:
        main(*map(int, sys.argv[1:]))
