"""Commits that share a sync: what was answered or seen survives a kill, and nobody sees half of anything.

    python3 -B tests/crash/group.py [ROUNDS] [SECONDS]

RATTLED names the server. In each round sessions of every kind below commit side by side
until the server is killed. Then it starts again on the same data, which is checked.
"""
import multiprocessing
import os
import random
import shutil
import sys
import tempfile
import time

import reopen

LOGS, MOVES, SKEWS, READERS, ACCOUNTS, PAIRS, HOTS, ROWS = 8, 4, 3, 2, 60, 6, 8, 2
# Sessions that change the schema in long transactions: those of tables beside everybody else, the others in
# database `apart`, whose schema only one of them can change at a time.
TABLES, OBJECTS = 2, 2
SETUP = f"""
create table log(s int, n int, o int, k int, primary key(s, n));
create table moves(s int, n int, primary key(s, n));
create table account(id int primary key, v int not null);
insert into account select i, 1000 from generate_series(1, {ACCOUNTS}) i;
create table pair(id int, side int, v int not null, primary key(id, side));
insert into pair select i, j, 50 from generate_series(1, {PAIRS}) i, generate_series(0, 1) j;
create table other(i int);
create table hot(id int primary key, v int not null);
insert into hot select i, 0 from generate_series(1, {ROWS}) i;
create sequence counter"""


class Gone(Exception):
    pass


def ask(conn, sql, allowed=()):
    """The rows of the last statement, or None after an allowed error."""
    try:
        results = conn.query(sql).results
    except (OSError, reopen.pgclient.ProtocolError) as e:
        raise Gone(str(e))
    for r in results:
        if r.error:
            if r.error["C"].startswith("57P"):
                raise Gone(r.error["M"])
            assert r.error["C"] in allowed, (sql, r.error)
            return None
    return results[-1].rows


def write_log(conn, me, answered):
    """Each row names a row of another session that was seen before it."""
    n = answered[me] + 1
    o = random.randrange(LOGS)
    ask(conn, f"insert into log select {me}, {n}, {o}, coalesce(max(n), 0) from log where s = {o}")
    answered[me] = n


def move(conn, me, answered):
    n = answered[me] + 1
    a, b = random.sample(range(1, ACCOUNTS + 1), 2)
    done = ask(conn, f"begin; update account set v = v - 1 where id = {a}; update account set v = v + 1 where id = {b};"
                     f"insert into moves values ({me}, {n}); commit", ("40P01",))
    if done is None:
        ask(conn, "rollback")
    else:
        answered[me] = n


def skew(conn, me, _):
    """Takes from its side as long as both together have enough."""
    p, side = random.randint(1, PAIRS), me % 2
    rows = ask(conn, f"begin isolation level serializable; select sum(v) from pair where id = {p}", ("40001",))
    if rows and int(rows[0][0]) >= 30:
        rows = ask(conn, f"update pair set v = v - 30 where id = {p} and side = {side}", ("40001", "40P01"))
    elif rows:
        rows = ask(conn, f"update pair set v = 50 where id = {p}", ("40001", "40P01"))
    ask(conn, "commit", ("40001",))
    ask(conn, "rollback")


class Counters:
    """What clients know of the hot rows."""

    def __init__(self):
        self.told = multiprocessing.Array("i", HOTS * (ROWS + 1))
        self.seen = multiprocessing.Array("i", ROWS + 1)
        # The row whose increment a session has asked for and not heard of.
        self.asked = multiprocessing.Array("i", HOTS)

    def saw(self, row, v):
        with self.seen.get_lock():
            self.seen[row] = max(self.seen[row], int(v))

    def count(self, row):
        return sum(self.told[row::ROWS + 1])


def hot(conn, me, counters):
    """All write the same rows. A value counts as seen once the transaction that got it has ended."""
    row = random.randint(1, ROWS)
    add = f"update hot set v = v + 1 where id = {row} returning v"
    lock = f"select v from hot where id = {row} for update"
    kind = random.choice(["plain", "plain", "block", "lock", "undo", "skip", "none", "look"])
    if kind in ("plain", "block"):
        counters.asked[me] = row
        if kind == "plain":
            v = ask(conn, add)[0][0]
        else:
            ask(conn, "begin")
            v = ask(conn, add)[0][0]
            after = ask(conn, f"select v from hot where id = {row}")[0][0]
            assert after == v, f"wrote {v}, then read {after}"
            ask(conn, "commit")
        counters.told[me * (ROWS + 1) + row] += 1
        counters.asked[me] = 0
        counters.saw(row, v)
    elif kind in ("lock", "undo"):
        ask(conn, "begin")
        v = ask(conn, lock)[0][0]
        after = ask(conn, f"select v from hot where id = {row}")[0][0]
        assert after == v, f"locked {v}, then read {after}"
        ask(conn, "commit" if kind == "lock" else "rollback")
        counters.saw(row, v)
    elif kind == "skip":
        for v, in ask(conn, lock + " skip locked"):
            counters.saw(row, v)
    elif kind == "look":
        for one, v in ask(conn, "select id, v from hot"):
            counters.saw(int(one), v)
    else:
        ask(conn, f"update hot set v = 0 where id = {row} and v < 0")


def read(conn, me, _, last={}):
    """What was seen stays, sums are whole, and every row's transaction counts as finished."""
    level = random.choice(["read committed", "repeatable read"])
    ask(conn, f"begin isolation level {level}")
    seen = {int(s): int(n) for s, n in ask(conn, "select s, max(n) from log group by s")}
    for s, n in last.items():
        assert seen.get(s, 0) >= n, f"session {s}: {n} was seen, now {seen.get(s)}"
    last.update(seen)
    assert int(ask(conn, "select sum(v) from account")[0][0]) == 1000 * ACCOUNTS
    rows = ask(conn, "select s, n from log where not pg_visible_in_snapshot(xmin::text::xid8, pg_current_snapshot())")
    assert not rows, f"visible, but its transaction is running: {rows[:3]}"
    ask(conn, "commit")


def disturb(conn, me, _):
    """What needs everything before it published."""
    ask(conn, random.choice(["create table if not exists extra(i int); drop table extra", "truncate other", "vacuum other",
                             "begin; insert into other values (1); notify news, 'x'; commit", "select nextval('counter')",
                             "insert into other select i from generate_series(1, 50) i", "analyze other", "checkpoint",
                             "do $$ begin insert into other values (2); end $$"]), ("40001", "40P01"))
    time.sleep(random.random() * .05)


def define(conn, me, answered, objects):
    """Each transaction replaces the objects of the session's last one, and stays open for a while."""
    n = answered[me] + 1
    old, new = f"s{me}_{n - 1}", f"s{me}_{n}"
    ask(conn, "begin")
    if objects:
        done = ask(conn, f"create type e{new} as enum('a', 'b'); create sequence q{new} start {n};"
                         f"create function f{new}() returns int language sql as 'select {n}'; drop type if exists e{old}", ("40P01",))
        if done is not None and me == 0:
            done = ask(conn, "create extension if not exists hstore" if n % 2 else "drop extension if exists hstore", ("40P01",))
        if done is not None:
            done = ask(conn, f"drop sequence if exists q{old}; drop function if exists f{old}()", ("40P01",))
    else:
        done = ask(conn, f"create table t{new}(i int primary key, v int); insert into t{new} select i, {n} from generate_series(1, 200) i;"
                         f"alter table t{new} alter v type bigint; create index on t{new}(v); drop table if exists t{old}", ("40P01",))
    if done is not None:
        done = ask(conn, f"insert into defined values ({me}, {n})")
    time.sleep(random.random() * .2)
    if done is None or random.random() < .2:
        # What it made must be gone, too.
        ask(conn, "rollback")
    else:
        ask(conn, "commit")
        answered[me] = n


def tables(conn, me, answered):
    define(conn, me, answered, False)


def objects(conn, me, answered):
    define(conn, me, answered, True)


def compact(conn, me, _):
    """New files for tables that others write."""
    ask(conn, random.choice(["vacuum full log", "vacuum full moves", "reindex table log", "reindex table account", "vacuum full account"]),
        ("40001", "40P01"))
    time.sleep(random.random() * .3)


def session(port, step, me, answered, failed, database):
    random.seed(os.getpid())
    try:
        # Not server.connect(): only its parent process can ask whether the server runs.
        with reopen.pgclient.connect("127.0.0.1", port, database=database, timeout=60) as conn:
            while True:
                step(conn, me, answered)
    except (Gone, ConnectionError, reopen.pgclient.ProtocolError):
        pass
    except Exception as e:
        failed.put(f"{step.__name__} {me}: {type(e).__name__} {e}")
        raise


def contiguous(conn, table, answered, why):
    count = {int(s): (int(a), int(b), int(c)) for s, a, b, c in
             ask(conn, f"select s, count(*), min(n), max(n) from {table} group by s")}
    for s, told in enumerate(answered):
        rows, first, last = count.get(s, (0, 1, 0))
        assert first == 1 and rows == last, f"{why}: {table} {s} has {rows} rows up to {last}"
        assert told <= last <= told + 1, f"{why}: {table} {s} was told {told}, has {last}"
        answered[s] = last


def whole(server, database, answered, kinds, why):
    """Of every session there are the objects of its last transaction, all of them and no others."""
    with server.connect(database=database) as conn:
        contiguous(conn, "defined", answered, why)
        have = {name for name, in ask(conn, "select relname from pg_class where relname ~ '^[tq]s[0-9]' and relkind in ('r','S') "
                "union select typname from pg_type where typname ~ '^es[0-9]' union select proname from pg_proc where proname ~ '^fs[0-9]'")}
        want = {f"{kind}s{s}_{n}" for s, n in enumerate(answered) if n for kind in kinds}
        assert have == want, f"{why}: {database} has {sorted(have)} instead of {sorted(want)}"
        for s, n in enumerate(answered):
            if n and "t" in kinds:
                rows = ask(conn, f"select count(*), min(v), max(v), pg_typeof(max(v)) from ts{s}_{n}")
                assert rows == [["200", str(n), str(n), "bigint"]], f"{why}: ts{s}_{n} has {rows}"
                rows = ask(conn, f"set enable_seqscan=off; select count(*) from ts{s}_{n} where v = {n}")
                assert rows == [["200"]], f"{why}: the index of ts{s}_{n} finds {rows}"
            elif n:
                rows = ask(conn, f"select fs{s}_{n}(), nextval('qs{s}_{n}') >= {n}, enum_range(null::es{s}_{n})")
                assert rows == [[str(n), "t", "{a,b}"]], f"{why}: the objects of {s} give {rows}"


def check(server, logged, moved, counters, why):
    with server.connect() as conn:
        contiguous(conn, "log", logged, why)
        contiguous(conn, "moves", moved, why)
        lost = ask(conn, "select a.* from log a where k > 0 and not exists (select from log b where b.s = a.o and b.n = a.k) limit 3")
        assert not lost, f"{why}: seen by a commit that is there, but gone: {lost}"
        assert int(ask(conn, "select sum(v) from account")[0][0]) == 1000 * ACCOUNTS, why
        for row, v in ask(conn, "select id, v from hot"):
            row, v = int(row), int(v)
            told, doubt = counters.count(row), list(counters.asked).count(row)
            assert v >= counters.seen[row], f"{why}: hot row {row} has {v}, but {counters.seen[row]} was seen"
            assert told <= v <= told + doubt, f"{why}: hot row {row} has {v}, {told} were answered and {doubt} in doubt"
            # Those in doubt are decided now.
            counters.told[row] += v - told
        counters.asked[:] = [0] * HOTS
        skewed = ask(conn, "select id, sum(v) from pair group by id having sum(v) < 0")
        assert not skewed, f"{why}: write skew {skewed}"


def main(rounds=4, seconds=3, define=True, often=True, more=()):
    """Without `define`, nobody but `disturb` changes definitions, or keeps a transaction open for long.
    If that isn't `often`, as with slow syncs, some rounds may have no such change, but not all.
    The statements `more` also come before the first round."""
    folder = tempfile.mkdtemp(prefix="group.", dir=os.environ.get("TEST_TMPDIR"))
    server = reopen.Server(folder + "/data")
    logged, moved = multiprocessing.Array("i", LOGS), multiprocessing.Array("i", MOVES)
    counters = Counters()
    tabled, objected = multiprocessing.Array("i", TABLES), multiprocessing.Array("i", OBJECTS)
    try:
        with server.connect() as conn:
            for sql in (*SETUP.split(";"), *more):
                ask(conn, sql)
            ask(conn, "create database apart")
        for database in ("rattledb", "apart"):
            with server.connect(database=database) as conn:
                ask(conn, "create table defined(s int, n int, primary key(s, n))")
        for i in range(rounds):
            failed, before = multiprocessing.Queue(), sum(logged) + sum(moved)
            warm, defined = sum(counters.told), [sum(tabled), sum(objected)]
            work = [(write_log, n, logged) for n in range(LOGS)] + [(move, n, moved) for n in range(MOVES)] \
                + [(skew, n, None) for n in range(SKEWS)] + [(read, n, None) for n in range(READERS)] + [(disturb, 0, None)] \
                + [(hot, n, counters) for n in range(HOTS)]
            if define:
                work += [(tables, n, tabled) for n in range(TABLES)] + [(objects, n, objected) for n in range(OBJECTS)] \
                    + [(compact, 0, None)]
            sessions = [multiprocessing.Process(target=session, args=(server.port, step, n, answered, failed, "apart" if step is objects else "rattledb"), daemon=True)
                        for step, n, answered in work]
            for p in sessions:
                p.start()
            time.sleep(seconds * random.uniform(.5, 1.5))
            wrong = [] if failed.empty() else [failed.get()]
            server.stop()
            for p in sessions:
                p.join(60)
            assert not wrong and failed.empty(), wrong or failed.get()
            done = sum(logged) + sum(moved) - before
            assert done > 0, f"nothing was committed; {server.said()}"
            warm = sum(counters.told) - warm
            defined = [sum(tabled) - defined[0], sum(objected) - defined[1]]
            assert min(defined) > 0 or not define or not often, f"no schema was changed: {defined}; {server.said()}"
            server.start()
            whole(server, "rattledb", tabled, "t", f"round {i + 1}")
            whole(server, "apart", objected, "eqf", f"round {i + 1}")
            check(server, logged, moved, counters, f"round {i + 1}")
            print(f"round {i + 1}: {done} commits and {warm} of hot rows answered, {sum(defined)} schema changes, all there", flush=True)
        # On a busy machine a round can end before the first of them is answered.
        assert sum(counters.told) > 0, "no hot row was ever changed"
        assert min(sum(tabled), sum(objected)) > 0 or not define, "no schema was ever changed"
        print("ok group")
    finally:
        server.stop()
        shutil.rmtree(folder, ignore_errors=True)


if __name__ == "__main__":
    main(*map(int, sys.argv[1:]))
