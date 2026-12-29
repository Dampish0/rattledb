"""An UPDATE that fills a column of all rows in the table's definition or beside its rows, against a model that keeps the rows plainly.

    python3 -B tests/crash/fills.py [ROUNDS] [SECONDS]

RATTLED names the server. One session adds columns, fills them, writes rows, undoes some of it and
vacuums, while others keep old snapshots. Every way to read the table has to give what the model
says. A backup is made meanwhile, and a standby made from it has to agree too. Then the server is killed.
"""
import copy
import itertools
import os
import random
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time

import reopen
from columns import Gone, answer, ask
from protocol import bind, execute, parse, sync, transcript

# A fill of an old column needs 5000.
ROWS = [8000, 2000, 8000]
MOST = 6
NAMES = itertools.count()
# A type, and the default of ADD COLUMN with the value that rows show then.
KINDS = [("int", None, None), ("int", "7", "7"), ("bigint", None, None), ("text", None, None), ("text", "'old'", "old"), ("text", None, None)]


class Model:
    def __init__(self, rng, name, rows):
        self.rng, self.name = rng, name
        self.columns, self.indexed = {}, set()
        self.made = 1
        self.rows = {i: {"k": str(i % 50), "pad": "p" * 20, "~": None} for i in range(1, rows + 1)}
        self.next = rows + 1

    def start(self):
        n = self.name
        return (f"create table {n} (id int primary key, k int, pad text); insert into {n} select g, g % 50, repeat('p', 20) "
                f"from generate_series(1, {len(self.rows)}) g; create index {n}_k on {n} (k)")

    def add(self):
        kind, default, shown = self.rng.choice(KINDS)
        name = f"c{self.made}"
        self.made += 1
        self.columns[name] = kind
        for row in self.rows.values():
            row[name] = shown
        check = f" check ({name} is null or {name} <> '-1')" if self.rng.random() < .3 else ""
        return f"alter table {self.name} add {name} {kind}" + (f" default {default}" if default else "") + check

    def value(self, name):
        """An expression, and what it is for a row."""
        rng, kind = self.rng, self.columns[name]
        if rng.random() < .1:
            return "null", lambda row: None
        if kind == "text":
            v = rng.choice(["x", "Yy", "a longer text " * 4])
            return rng.choice([(f"'{v}'", lambda row: v), (f"upper('{v}')", lambda row: v.upper()),
                               (f"coalesce({name}, '{v}')", lambda row: v if row[name] is None else row[name]),
                               (f"{name} || '+'", lambda row: None if row[name] is None else row[name] + "+")])
        v = rng.randrange(1000)
        if rng.random() < .5:
            # Each row gets its own.
            return rng.choice([("k * 2", lambda row: str(int(row["k"]) * 2)), (f"{name} + k", lambda row: None if row[name] is None else str(int(row[name]) + int(row["k"]))),
                               (f"k * k + {v}", lambda row: str(int(row["k"]) ** 2 + v)), ("nullif(k, 7)", lambda row: None if row["k"] == "7" else row["k"]),
                               (f"case when k < 9 then {v} else k end", lambda row: str(v) if int(row["k"]) < 9 else row["k"])])
        return rng.choice([(f"{v}", lambda row: str(v)), (f"{v} + length('abc')", lambda row: str(v + 3)),
                           (f"coalesce({name}, {v})", lambda row: str(v) if row[name] is None else row[name]),
                           (f"{name} + 1", lambda row: None if row[name] is None else str(int(row[name]) + 1))])

    def fill(self, token):
        """UPDATE of all rows, or of those that a condition on the column picks."""
        rng, t = self.rng, self.name
        # The last columns are those that rows lack.
        name = rng.choice(list(self.columns)[-1:] * 5 + list(self.columns)[-2:])
        text, new = self.value(name)
        where, picks = rng.choice([("", lambda row: True)] * 9 + [(f" where {name} is null", lambda row: row[name] is None)] * 5
                                  + [(f" where {name} is not null", lambda row: row[name] is not None), (" where k < 60", lambda row: True),
                                     (" where k < 10", lambda row: int(row["k"]) < 10)])
        both = [(name, text, new)]
        other = rng.choice(list(self.columns)[-3:])
        if other != name and rng.random() < .15:
            both.append((other, *self.value(other)))
        n = 0
        for row in self.rows.values():
            if picks(row):
                for c, v in [(c, f(row)) for c, _, f in both]:
                    row[c] = v
                row["~"] = token
                n += 1
        sets = ", ".join(f"{c} = {x}" for c, x, _ in both)
        if rng.random() < .2:
            p = f"p{next(NAMES)}"
            return f"prepare {p}(int) as update {t} set {sets}{where or ' where $1 = 1'}; execute {p}(1)", n
        return f"update {t} set {sets}{where}", n

    def step(self, token):
        """Change the model: the SQL that does the same, and whether it leaves readers alone."""
        rng, t = self.rng, self.name
        what = rng.choices(["add", "fill", "insert", "update", "delete", "index", "drop", "type"], [4, 8, 3, 4, 2, 1, .5, .3])[0]
        if what == "add" and len(self.columns) >= MOST:
            what = "drop"
        if what == "add" or not self.columns:
            return self.add(), False
        if what == "fill":
            return self.fill(token)[0], True
        if what == "insert":
            n = rng.choice([1, 5, 50])
            some = [c for c in self.columns if rng.random() < .3 and self.columns[c] != "text"]
            # Without a value a new row has the column's default, which the model doesn't keep.
            names = ", ".join(["id", "k", "pad"] + list(self.columns))
            values = ", ".join(["g", "g % 50", "'n'"] + ["g" if c in some else "null" for c in self.columns])
            for i in range(self.next, self.next + n):
                self.rows[i] = {"k": str(i % 50), "pad": "n", "~": token} | {c: str(i) if c in some else None for c in self.columns}
            self.next += n
            return f"insert into {t} ({names}) select {values} from generate_series({self.next - n}, {self.next - 1}) g", True
        low = rng.randrange(1, self.next)
        some = [i for i in range(low, low + rng.choice([1, 10, 100])) if i in self.rows]
        if what in ("update", "delete") and not some or what == "index" and self.indexed:
            return "select 1", True
        within = some and f"id between {some[0]} and {some[-1]}"
        if what == "delete":
            for i in some:
                del self.rows[i]
            return f"delete from {t} where {within}", True
        name = rng.choice(list(self.columns))
        if what == "update" and rng.random() < .5:
            for i in some:
                self.rows[i] |= {"pad": "u", "~": token}
            return f"update {t} set pad = 'u' where {within}", True
        if what == "update":
            for i in some:
                self.rows[i] |= {name: "5", "~": token}
            return f"update {t} set {name} = '5' where {within}", True
        if what == "index":
            self.indexed.add(name)
            return f"create index on {t} ({name})", False
        # What these make of `xmin` is of no interest.
        for row in self.rows.values():
            row["~"] = None
        if what == "drop":
            del self.columns[name]
            self.indexed.discard(name)
            for row in self.rows.values():
                del row[name]
            return f"alter table {t} drop {name}", False
        if self.columns[name] == "int":
            self.columns[name] = "bigint"
            return f"alter table {t} alter {name} type bigint", False
        return "select 1", True

    def differs(self, conn, whole=True):
        """What the server shows otherwise, however it is asked. Within a transaction if not `whole`."""
        rng, t, names = random.Random(self.made), self.name, ["k", "pad"] + list(self.columns)
        rows = self.rows
        want = [[str(i)] + [rows[i][c] for c in names] for i in sorted(rows)]
        got = [list(r) for r in ask(conn, f"select *, xmin from {t} order by id")]
        if [r[:-1] for r in got] != want:
            wrong = [(a, b) for a, b in zip(got, want) if a[:-1] != b][:2]
            return f"{t}: {len(got)} rows for {len(want)}, {str(wrong)[:600]}"
        # Rows that one transaction wrote last have one xmin, and no others have it.
        known = {}
        for r in got:
            known.setdefault(rows[int(r[0])]["~"], set()).add(r[-1])
        known.pop(None, None)
        if any(len(x) > 1 for x in known.values()) or len({min(x) for x in known.values()}) < len(known):
            return f"{t}: xmin {str(known)[:600]}"
        for i in rng.sample(sorted(rows), min(4, len(rows))):
            for sql in (f"select * from {t} where id = {i}", f"select a.* from {t} a join {t} b using (id) where b.id = {i}",
                        f"select * from {t} where ctid = (select ctid from {t} where id = {i})"):
                if [list(r) for r in ask(conn, sql)] != [[str(i)] + [rows[i][c] for c in names]]:
                    return f"{sql}: {ask(conn, sql)} for {rows[i]}"
        some = [[str(i)] + [rows[i][c] for c in names] for i in sorted(rows) if rows[i]["k"] == "7"]
        if [list(r) for r in ask(conn, f"select * from {t} where k = 7 order by id")] != some:
            return f"{t}: by the index of k"
        for c in self.columns:
            sums = {}
            for row in rows.values():
                sums[row[c]] = sums.get(row[c], 0) + 1
            if {r[0]: int(r[1]) for r in ask(conn, f"select {c}, count(*) from {t} group by {c}")} != sums:
                return f"{t}.{c}: by groups"
            if ask(conn, f"select count(*), count({c}) from {t}") != [[str(len(rows)), str(len(rows) - sums.get(None, 0))]]:
                return f"{t}.{c}: by count"
            for value in rng.sample(sorted(v for v in sums if v is not None), min(2, len(sums) - (None in sums))):
                for way in ("on", "off"):
                    if ask(conn, f"set enable_seqscan = {way}; select count(*) from {t} where {c} = '{value}'") != [[str(sums[value])]]:
                        return f"{t}.{c} = {value}: seqscan {way}"
                ask(conn, "set enable_seqscan = on")
            if self.columns[c] != "text":
                total = sum(int(v) * n for v, n in sums.items() if v is not None)
                if ask(conn, f"select coalesce(sum({c}), 0) from {t}") != [[str(total)]]:
                    return f"{t}.{c}: by sum"
        lines = list(transcript(conn, [parse(f"copy {t} to stdout"), bind(), execute(), sync]))
        copied = [bytes.fromhex(line[2:]).decode()[:-1].split("\t") for line in lines if line.startswith("d ")]
        if sorted(str([None if v == "\\N" else v for v in r]) for r in copied) != sorted(map(str, want)):
            return f"{t}: by COPY, {lines[:3]}"
        if whole:
            ask(conn, "begin")
        walk = f"walk{next(NAMES)}"
        ask(conn, f"declare {walk} cursor for select * from {t} order by id")
        got = []
        while len(got) < 3000:
            more = ask(conn, f"fetch 700 from {walk}")
            got += [list(r) for r in more]
            if len(more) < 700:
                break
        ask(conn, "commit" if whole else f"close {walk}")
        return None if got == want[:len(got)] and len(got) >= min(len(want), 3000) else f"{t}: by a cursor"


class Work:
    """One session that writes until it is told to stop or the server is gone."""

    def __init__(self, server, model):
        self.server, self.model, self.maybe = server, model, model
        self.done = self.noted = self.fills = self.token = 0
        self.stop, self.error, self.said = False, None, []

    def start(self):
        self.stop = False
        self.thread = threading.Thread(target=self.run)
        self.thread.start()

    def end(self):
        self.stop = True
        self.thread.join()
        if self.error:
            raise self.error

    def run(self):
        try:
            with self.connect() as conn:
                self.write(conn)
        except (Gone, ConnectionError, OSError):
            pass
        except BaseException as e:
            print("the last statements:", *self.said[-25:], sep="\n    ", flush=True)
            self.error = e

    def connect(self):
        try:
            return self.server.connect()
        except RuntimeError as e:
            # The kill can come between two sessions. Any other end is an error.
            if self.server.process.poll() == -signal.SIGKILL:
                raise Gone(str(e))
            raise

    def say(self, conn, sql):
        self.said.append(sql)
        return ask(conn, sql)

    def write(self, conn):
        rng, old = self.model.rng, []
        while not self.stop:
            new = copy.deepcopy(self.model)
            new.rng = rng
            self.token += 1
            if rng.random() < .55:
                self.alone(conn, new, old)
            else:
                self.block(conn, new, old)
            for reader, seen in old[:1] if rng.random() < .3 else []:
                wrong = seen.differs(reader, False)
                assert not wrong, "an old snapshot: " + wrong
            if rng.random() < .15 and len(old) < 3:
                reader = self.connect()
                old.append((reader, self.model))
                ask(reader, f"begin isolation level repeatable read; select count(*) from {self.model.name}")
            if rng.random() < .15:
                wrong = self.model.differs(conn)
                assert not wrong, wrong
            if rng.random() < .1:
                self.close(old)
                self.say(conn, rng.choice(["vacuum ", "analyze ", "vacuum full "]) + self.model.name)
        self.close(old)

    def close(self, old):
        while old:
            old.pop()[0].close()

    def alone(self, conn, new, old):
        """A fill or another statement by itself."""
        if new.columns and new.rng.random() < .7:
            sql, count = new.fill(self.token)
            before = ask(conn, "select pg_current_wal_lsn()")[0][0]
            self.maybe = new
            self.said.append(sql)
            tag = answer(conn, sql)[-1].tag
            assert tag == f"UPDATE {count}", (sql, tag, count)
            wrote = int(ask(conn, f"select pg_current_wal_lsn() - '{before}'::pg_lsn")[0][0])
            self.fills += 1
            self.noted += count > 1000 and wrote < 60 * count
        else:
            sql, beside = new.step(self.token)
            if not beside:
                self.close(old)
            self.maybe = new
            self.say(conn, sql)
        self.model, self.done = new, self.done + 1

    def block(self, conn, new, old):
        """A transaction, which has the table alone if it changes it first."""
        rng = new.rng
        self.say(conn, "begin")
        if len(new.columns) < MOST and rng.random() < .6:
            self.close(old)
            self.say(conn, new.add())
        for _ in range(rng.choice([1, 2, 4])):
            if rng.random() < .3:
                kept = copy.deepcopy(new)
                self.say(conn, "savepoint s")
                for _ in range(rng.choice([1, 2])):
                    sql, beside = new.step(self.token)
                    if not beside:
                        self.close(old)
                    self.say(conn, sql)
                self.say(conn, "rollback to s")
                kept.rng, kept.made = rng, new.made
                new = kept
            sql, beside = new.step(self.token)
            if not beside:
                self.close(old)
            self.say(conn, sql)
        if rng.random() < .3:
            wrong = new.differs(conn, False)
            assert not wrong, "in the transaction: " + wrong
        if rng.random() < .25:
            self.say(conn, "rollback")
        else:
            self.maybe = new
            self.say(conn, "commit")
            self.model, self.done = new, self.done + 1


class Standby(reopen.Server):
    def __init__(self, data, upstream):
        self.upstream = upstream
        subprocess.run([reopen.BINARY, "basebackup", "--from", f"127.0.0.1:{upstream}", "--data", data], check=True, capture_output=True, timeout=90)
        super().__init__(data)

    def options(self):
        return ["--standby-of", f"127.0.0.1:{self.upstream}"]

    def follows(self, server, model):
        """What it shows otherwise once it has all of the log."""
        with server.connect() as conn:
            end = ask(conn, "select pg_current_wal_lsn()")[0][0]
        until = time.time() + 60
        with self.connect() as conn:
            while ask(conn, f"select pg_last_wal_replay_lsn() >= '{end}'") != [["t"]]:
                assert time.time() < until, "the standby doesn't catch up"
                time.sleep(.02)
            return model.differs(conn)


def beside(server, seconds):
    """Sessions that fill, write, lock and read one table at once: no row misses a fill, and no statement sees half of one."""
    rows, end, errors, done = 5000, time.time() + seconds, [], []

    def session(run):
        def body():
            try:
                with server.connect() as conn:
                    rng, n = random.Random(run.__name__), 0
                    while time.time() < end and not errors:
                        run(conn, rng, n)
                        n += 1
                    done.append((run.__name__, n))
            except BaseException as e:
                errors.append(e)
        return threading.Thread(target=body)

    def one_fill(conn, rng, n):
        assert int(answer(conn, "update b set c = c + 1")[-1].tag.split()[1]) >= rows
        time.sleep(rng.choice([0, .002, .02]))

    def other_fill(conn, rng, n):
        if not n:
            ask(conn, "prepare f as update b set c = c + 1 where c is not null")
        answer(conn, "execute f")
        time.sleep(rng.choice([0, .002, .02]))

    def insert(conn, rng, n):
        ask(conn, f"insert into b values ({rows + 1 + n}, 1, 'new', 0)")
        time.sleep(.005)

    def update(conn, rng, n):
        ask(conn, f"update b set pad = 'u{n}' where id = {rng.randrange(400) + 1}")
        time.sleep(.003)

    def lock(conn, rng, n):
        ask(conn, f"begin; select id from b where id = {rng.randrange(rows) + 1} for {rng.choice(['update', 'share', 'key share'])}")
        time.sleep(rng.choice([0, .01]))
        ask(conn, "commit")

    def refer(conn, rng, n):
        ask(conn, f"insert into child values ({rng.randrange(rows) + 1})")
        time.sleep(.004)

    def tend(conn, rng, n):
        ask(conn, rng.choice(["vacuum b", "analyze b", "checkpoint"]))
        time.sleep(.1)

    last = {}

    def rising(name, got):
        assert len(got) == 1, (name, got[:5])
        value = int(got[0][0])
        assert value >= last.get(name, 0), (name, value, last[name])
        last[name] = value

    def read(conn, rng, n):
        rising("groups", ask(conn, f"select c, count(*) from b where id <= {rows} group by c"))
        rising("both", ask(conn, f"select x.c from b x join b y on x.id = y.id + 1 where y.id < {rows} group by x.c, y.c"))

    def point(conn, rng, n):
        if not n:
            ask(conn, "prepare p(int) as select c from b where id = $1; prepare k(int) as select distinct c from b where k = $1 and id <= 5000")
        rising("point", ask(conn, f"execute p({rng.randrange(rows) + 1})"))
        rising("index", ask(conn, f"execute k({rng.randrange(50)})"))

    def old(conn, rng, n):
        ask(conn, "begin isolation level repeatable read")
        first = ask(conn, "select c, count(*) from b group by c order by c")
        for _ in range(4):
            time.sleep(.01)
            assert ask(conn, "select c, count(*) from b group by c order by c") == first
        ask(conn, "commit")

    with server.connect() as conn:
        ask(conn, f"create table b (id int primary key, k int, pad text); insert into b select g, g % 50, 'p' from generate_series(1, {rows}) g; "
                  "create index on b (k); create table child (id int references b); alter table b add c int not null default 0")
    threads = [session(run) for run in (one_fill, other_fill, insert, update, lock, refer, tend, read, point, old)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    if errors:
        raise errors[0]
    done = dict(done)
    with server.connect() as conn:
        got = ask(conn, f"select c, count(*) from b where id <= {rows} group by c")
        assert got == [[str(done["one_fill"] + done["other_fill"]), str(rows)]], (got, done)
        ask(conn, "drop table child, b")
    print("beside each other:", ", ".join(f"{k} {v}" for k, v in sorted(done.items())), flush=True)


def portals(conn):
    """Portals and cursors that are half read when the table is filled. PostgreSQL gives the same."""
    ask(conn, "create table q (id int primary key); insert into q select g from generate_series(1, 2000) g; alter table q add c int")

    def rows(*messages):
        lines = list(transcript(conn, [*messages, sync]))
        assert not any(line.startswith("E") for line in lines), lines
        return [bytes.fromhex(line.split()[-1])[6:].decode() for line in lines if line.startswith("D ")]

    def both(fill):
        """A part before the fill, one after it, and what a new query shows."""
        return [parse("select concat(id, '=', c) from q order by id limit 1500"), bind(portal="p"), execute("p", 1),
                parse(fill), bind(), execute(), execute("p", 2), parse("select concat(count(*), '=', c) from q group by c"), bind(), execute()]

    assert rows(*both("update q set c = 1")) == ["1=", "2=", "3=", "2000=1"]
    assert rows(*both("update q set c = c + 1")) == ["1=1", "2=1", "3=1", "2000=2"]
    ask(conn, "begin")
    ask(conn, "alter table q add d int")
    assert rows(*both("update q set c = 3, d = 1")) == ["1=2", "2=2", "3=2", "2000=3"]
    assert rows(execute("p", 1)) == ["4=2"]
    ask(conn, "commit")
    ask(conn, "alter table q add e int; begin; declare h cursor with hold for select e from q; commit; update q set e = 5")
    assert ask(conn, "fetch 2 from h") == [[None], [None]]
    assert ask(conn, "select e, count(*) from q group by e") == [["5", "2000"]]
    ask(conn, "close h; drop table q")


def kills(server, rng, rounds=16):
    """The server is killed while a fill, its COMMIT or what ends it runs: all rows have it or none, and what was acknowledged stays."""
    rows = 40000
    with server.connect() as conn:
        ask(conn, f"create table f (id int primary key, k int, c int); insert into f select g, g % 100, 0 from generate_series(1, {rows}) g; create index on f (k)")
        total = int(ask(conn, "select sum(k) from f")[0][0])
    now, acked, found = 0, 0, 0
    for n in range(rounds):
        by = n + 2
        sql, new = rng.choice([(f"update f set c = k * {by}", total * by)] * 4 + [("update f set c = c + 1", now + rows)] * 2 + [
            (f"begin; lock table f; update f set c = 1; update f set c = k * {by}; update f set c = 5 where id = 7; commit", total * by - 7 * by + 5),
            (f"update f set c = 0 where id > 1; update f set c = k * {by}", total * by), (f"update f set c = c + 1 where id > {rows // 2}", now + rows - rows // 2),
            ("vacuum full f", now), ("vacuum f", now), ("checkpoint", now)])
        said = []

        def run():
            try:
                with server.connect() as conn:
                    said.append(ask(conn, "select 1"))
                    answer(conn, sql)
                    said.append(True)
            except (Gone, ConnectionError, OSError):
                pass
        thread = threading.Thread(target=run)
        thread.start()
        while thread.is_alive() and not said:
            time.sleep(.0005)
        time.sleep(rng.choice([rng.uniform(0, .01), rng.uniform(0, .04)]))
        server.stop()
        thread.join()
        server.start()
        with server.connect() as conn:
            got = int(ask(conn, "select sum(c) from f")[0][0])
            assert got in (now, new), (n, sql, got, now, new)
            assert len(said) < 2 or got == new, ("acknowledged", n, sql, got, new)
            some = rng.randrange(100)
            assert ask(conn, f"set enable_seqscan = off; select sum(c), count(*) from f where k = {some}") == ask(conn, f"set enable_seqscan = on; select sum(c + 0), count(*) from f where k + 0 = {some}")
            ask(conn, f"update f set c = c where id = {rng.randrange(rows) + 1}")
            assert int(ask(conn, "select sum(c) from f")[0][0]) == got
        acked, found, now = acked + (len(said) == 2), found + (got == new != now), got
    with server.connect() as conn:
        ask(conn, "drop table f")
    print(f"{rounds} kills, {acked} of them after the answer, {found} times the new values", flush=True)


def main(rounds=4, seconds=5):
    seed = int(os.environ.get("RATTLEDB_SEED", random.randrange(1 << 30)))
    print("seed", seed, flush=True)
    folder = tempfile.mkdtemp(prefix="fills.", dir=os.environ.get("TEST_TMPDIR"))
    server = reopen.Server(folder + "/data")
    done = fills = noted = 0
    try:
        with server.connect() as conn:
            portals(conn)
        kills(server, random.Random(seed))
        beside(server, seconds)
        for i in range(rounds):
            rng = random.Random(seed + i)
            model = Model(rng, f"t{i}", ROWS[i % len(ROWS)])
            with server.connect() as conn:
                for sql in model.start().split("; "):
                    ask(conn, sql)
            work = Work(server, model)
            work.start()
            time.sleep(seconds * rng.uniform(.1, .5))
            standby = Standby(f"{folder}/standby{i}", server.port)
            try:
                time.sleep(seconds * rng.uniform(.5, 1))
                work.end()
                with server.connect() as conn:
                    wrong = work.model.differs(conn)
                assert not wrong, f"round {i + 1}: {wrong}"
                wrong = standby.follows(server, work.model)
                assert not wrong, f"round {i + 1}, the standby: {wrong}"
            finally:
                standby.stop()
            work.start()
            time.sleep(seconds * rng.uniform(.3, 1))
            server.stop()
            work.end()
            server.start()
            with server.connect() as conn:
                wrong = work.model.differs(conn)
                if wrong and work.maybe is not work.model:
                    wrong = work.maybe.differs(conn) and wrong
                assert not wrong, f"round {i + 1}, after the kill: {wrong}"
                ask(conn, f"drop table t{i}")
            done, fills, noted = done + work.done, fills + work.fills, noted + work.noted
            print(f"round {i + 1}: {work.done} commits, {work.fills} fills alone, {work.noted} of them with few rows written", flush=True)
        assert noted, "no fill went to a definition"
        print("ok fills")
    finally:
        server.stop()
        shutil.rmtree(folder, ignore_errors=True)


if __name__ == "__main__":
    main(*map(int, sys.argv[1:]))
