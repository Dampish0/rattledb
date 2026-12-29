"""A server that is killed during a long commit, right after a CHECKPOINT beside it, starts again.

    python3 -B tests/crash/between.py [ROUNDS] [SEED]

RATTLED names the server. The first part of the log is gone by then, so what recovery needs to take the open
transaction back must be found from the checkpoint on. Its rows must not be there, and all others must.

Then one session changes most rows of a table again and again, which gives it new files, while others change the rest
of the rows, add some and take them out. The server is killed at any time, and so is a standby. Afterwards every
row must be there as its session was told, on both servers, and each index must find what a scan finds.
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

ROWS = 150000


SHARED = 20000
OTHERS = 3
RETRY = ("40001", "40P01")


class Rows:
    """What one session knows about the rows that only it changes: those of the last commit that was answered, and what
    they are if the one that wasn't answered happened."""

    def __init__(self, me, rows):
        self.me, self.rows, self.next, self.maybe = me, rows, 0, None

    def commit(self, conn, rows, work):
        self.maybe = rows
        work(conn)
        self.rows, self.maybe = rows, None

    def check(self, found, why):
        assert found in (self.rows, self.maybe), (
            why, self.me, len(found), len(self.rows), [(i, v, self.rows.get(i)) for i, v in found.items() if self.rows.get(i) != v][:3],
            [i for i in self.rows if i not in found][:3])
        self.rows, self.maybe = found, None

    def new(self, n):
        """Numbers that nobody else gives to rows."""
        self.next += n
        return [100000000 * (self.me + 1) + self.next - k for k in range(n)]


def most(conn, mine, rng):
    """A transaction that changes most of the table, or part of it, or gives up."""
    rows, more = dict(mine.rows), "x" * rng.choice([0, 0, 1, 40, 200])
    sql = ["begin"]
    if rng.random() < .3:
        sql += ["savepoint s", "delete from shared where owner = 0", "rollback to s"]
    kind = rng.random()
    if kind < .75:
        sql.append(f"update shared set a = a + 1, b = '{more}' where owner = 0")
        rows = {i: (a + 1, more) for i, (a, b) in rows.items()}
    else:
        sql.append(f"update shared set b = '{more}' where owner = 0")
        rows = {i: (a, more) for i, (a, b) in rows.items()}
    if rng.random() < .4:
        m = rng.randint(3, 9)
        sql.append(f"delete from shared where owner = 0 and id % {m} = 0")
        rows = {i: r for i, r in rows.items() if i % m}
        # None are missing if what was left had no such number.
        new = mine.new(SHARED - len(rows))
        if new:
            sql.append(f"insert into shared select i, 0, i % 1000, 'new' from generate_series({new[-1]}, {new[0]}) i")
        rows.update({i: (i % 1000, "new") for i in new})
    if rng.random() < .2:
        ask(conn, "; ".join(sql))
        ask(conn, "rollback")
        return
    if rng.random() < .2:
        # A cancel leaves all as it was, wherever it comes.
        sql.insert(1, f"set local statement_timeout = {rng.randint(1, 400)}")
        try:
            for part in sql:
                if ask(conn, part, ("57014",)) is None:
                    ask(conn, "rollback")
                    return
        except AssertionError:
            ask(conn, "rollback")
            raise
        ask(conn, "set local statement_timeout = 0")
    else:
        ask(conn, "; ".join(sql))
    mine.commit(conn, rows, lambda c: ask(c, "commit"))


def few(conn, mine, rng):
    rows = dict(mine.rows)
    kind = rng.random()
    if kind < .4 and rows:
        i, more = rng.choice(list(rows)), "y" * rng.choice([1, 30, 900])
        rows[i] = (rows[i][0] + 7, more)
        sql = f"update shared set a = a + 7, b = '{more}' where id = {i}"
    elif kind < .7 and len(rows) > 500:
        i = rng.choice(list(rows))
        del rows[i]
        sql = f"delete from shared where id = {i}"
    else:
        new = mine.new(rng.choice([1, 1, 5, 60]))
        rows.update({i: (i % 1000, "few") for i in new})
        sql = f"insert into shared values {','.join(f'({i}, {mine.me}, {i % 1000}, {chr(39)}few{chr(39)})' for i in new)}"
    mine.commit(conn, rows, lambda c: ask(c, sql))


def agree(conn, sessions, why):
    """Every row is what its session knows, and every index finds the rows that a scan does."""
    ask(conn, "set enable_indexscan = off; set enable_bitmapscan = off; set enable_indexonlyscan = off; set enable_seqscan = on")
    found = ask(conn, "select id, owner, a, b from shared")
    for mine in sessions:
        of = [(int(i), (int(a), b)) for i, owner, a, b in found if int(owner) == mine.me]
        assert len(of) == len(dict(of)), (why, mine.me, "rows are there twice")
        mine.check(dict(of), why)
    ask(conn, "set enable_seqscan = off; set enable_indexscan = on; set enable_bitmapscan = on; set enable_indexonlyscan = on")
    for key, low, at in (("id", "0", 0), ("a", "-1", 2), ("b", "''", 3)):
        rows = ask(conn, f"select {key} from shared where {key} >= {low} order by {key}")
        assert sorted(r[0] for r in rows) == sorted(r[at] for r in found), f"{why}: the index on {key} finds {len(rows)} rows of {len(found)}"
    for i, owner, a, b in random.sample(found, min(50, len(found))):
        assert ask(conn, f"select a, b from shared where id = {i}") == [(a, b)] or ask(conn, f"select a, b from shared where id = {i}") == [[a, b]], (why, i)


def beside(rounds, seed):
    rng = random.Random(seed)
    print("seed", seed, flush=True)
    folder = tempfile.mkdtemp(prefix="between.", dir=os.environ.get("TEST_TMPDIR"))
    server, second = reopen.Server(folder + "/data"), None
    try:
        with server.connect() as conn:
            ask(conn, "create table shared(id int primary key, owner int, a int, b text)")
            ask(conn, f"insert into shared select i, i % 100 / 95 * (1 + i % {OTHERS}), i % 1000, 'start' from generate_series(1, {SHARED}) i")
            ask(conn, "create index on shared(a); create index on shared(b)")
            ask(conn, "select pg_create_physical_replication_slot('copy')")
            sessions = [Rows(me, {}) for me in range(OTHERS + 1)]
            for i, owner, a, b in ask(conn, "select id, owner, a, b from shared"):
                sessions[int(owner)].rows[int(i)] = (int(a), b)
        subprocess.run([reopen.BINARY, "basebackup", "--from", f"127.0.0.1:{server.port}", "--data", folder + "/copy"],
                       check=True, capture_output=True, timeout=60)
        for i in range(rounds):
            upstream = server.port

            class Second(reopen.Server):
                def options(self):
                    return ["--standby-of", f"127.0.0.1:{upstream}", "--slot", "copy"]

            second = Second(folder + "/copy")
            kill = i % 2 == 0
            wrong, count, end = [], [0] * len(sessions), threading.Event()

            def run(step, mine, rng):
                try:
                    with server.connect() as conn:
                        while not end.is_set():
                            step(conn, mine, rng)
                            count[mine.me] += 1
                except (Gone, OSError, RuntimeError, reopen.pgclient.ProtocolError) as e:
                    if not kill:
                        wrong.append(f"{mine.me}: {type(e).__name__} {e}"[:600])
                except Exception as e:
                    wrong.append(f"{mine.me}: {type(e).__name__} {str(e)[:600]}")

            work = [threading.Thread(target=run, args=(few if s.me else most, s, random.Random(rng.random())), daemon=True) for s in sessions]
            for w in work:
                w.start()
            time.sleep(rng.uniform(1, 4))
            second.stop()
            second.start()
            time.sleep(rng.uniform(.2, 3))
            if kill:
                server.stop()
            end.set()
            for w in work:
                w.join(60)
            assert not wrong, wrong
            if kill:
                second.stop()
                server.start()
                with server.connect() as conn:
                    agree(conn, sessions, f"round {i + 1}")
            else:
                with server.connect() as conn, second.connect() as copy:
                    until, lsn = time.time() + 60, ask(conn, "select pg_current_wal_lsn()")[0][0]
                    while ask(copy, f"select coalesce(pg_last_wal_replay_lsn() >= '{lsn}', false)")[0][0] != "t":
                        assert time.time() < until, f"the standby stays behind: {second.said()}"
                        time.sleep(.02)
                    agree(copy, sessions, f"round {i + 1}, standby")
                    agree(conn, sessions, f"round {i + 1}")
                second.stop()
            second = None
            print(f"round {i + 1}: {count[0]} large and {sum(count[1:])} small transactions, {'killed' if kill else 'with a standby'}", flush=True)
        print("ok between others")
    finally:
        server.stop()
        if second:
            second.stop()
        shutil.rmtree(folder, ignore_errors=True)


def waiting():
    """Sessions that wait for rows of such a change go on from the rows that it leaves, wherever those are by then."""
    folder = tempfile.mkdtemp(prefix="between.", dir=os.environ.get("TEST_TMPDIR"))
    server = reopen.Server(folder + "/data")
    try:
        with server.connect() as conn:
            ask(conn, "create table t(id int primary key, a int, n int, b text)")
            ask(conn, "insert into t select i, 0, 0, 'x' from generate_series(1, 5000) i")
            ask(conn, "create index on t(a)")
        # The last two leave the row out of what the waiting statement looks for, and out of the table.
        changes = [("a = 1, b = repeat('long', 20)", True), ("b = 'short'", True), ("a = 5", False), (None, False)]
        for turn, (change, there) in enumerate(changes):
            wrong, ids = [], [7 + 800 * k for k in range(6)]

            def follow(i, conn):
                try:
                    # The third session has a snapshot from before.
                    old = i == ids[2]
                    if old:
                        ask(conn, "begin isolation level repeatable read; select count(*) from t")
                    ready.wait(60)
                    done = ask(conn, f"update t set n = n + 1 where id = {i} and a < 5 returning length(b), n", ("40001",))
                    if old:
                        assert done is None, "no 40001"
                        ask(conn, "rollback")
                    elif there:
                        assert len(done) == 1 and int(done[0][0]) == (80 if turn == 0 else 5) and int(done[0][1]) == turn + 1, done
                    else:
                        assert not done, done
                except Exception as e:
                    wrong.append(f"turn {turn}, row {i}: {type(e).__name__} {e}")

            ready = threading.Barrier(len(ids) + 1)
            with server.connect() as conn:
                ask(conn, f"begin; {'update t set ' + change if change else 'delete from t'}")
                work = [threading.Thread(target=follow, args=(i, server.connect()), daemon=True) for i in ids]
                for w in work:
                    w.start()
                ready.wait(60)
                time.sleep(.3)
                assert all(w.is_alive() for w in work), wrong
                ask(conn, "commit")
                for w in work:
                    w.join(60)
                assert not wrong and not any(w.is_alive() for w in work), wrong
                if there:
                    assert int(ask(conn, "select sum(n) from t")[0][0]) == (len(ids) - 1) * (turn + 1)
                if turn == 2:
                    ask(conn, "update t set a = 0")
        # A cursor is on a row that goes, and new rows come. It must not change one of those in its place.
        with server.connect() as conn, server.connect() as other:
            ask(conn, "create table u(id int primary key, n int, b text)")
            ask(conn, "insert into u select i, 0, 'x' from generate_series(1, 5000) i")
            for at in (2100, 2900, 4500):
                ask(other, f"begin; declare c cursor for select id from u where id = {at}")
                ask(other, "fetch c")
                ask(conn, "begin; delete from u where id % 5000 between 1000 and 4600; "
                          "insert into u select i + (select max(id) / 5000 * 5000 from u) + 5000, 0, 'new' from generate_series(1000, 4600) i; commit"
                    if at == 2100 else f"begin; delete from u where id <> {at + 1}; insert into u select i, 0, 'new' from generate_series(1, 4999) i "
                                       f"where i <> {at + 1}; commit")
                changed = ask(other, "update u set n = 1000 where current of c returning id", ("40001",))
                assert not changed or changed[0][0] == str(at), f"the cursor on row {at} changed {changed}"
                ask(other, "rollback")
                ask(conn, "truncate u; insert into u select i, 0, 'x' from generate_series(1, 5000) i")
        print("ok between waiting")
    finally:
        server.stop()
        shutil.rmtree(folder, ignore_errors=True)


def main(rounds=3, seed=None):
    waiting()
    beside(2 * rounds, seed or int(os.environ.get("RATTLEDB_SEED") or random.randrange(1 << 30)))
    folder = tempfile.mkdtemp(prefix="between.", dir=os.environ.get("TEST_TMPDIR"))
    server = reopen.Server(folder + "/data")
    met = 0
    try:
        with server.connect() as conn:
            ask(conn, "create table t(id int primary key, a int, b text)")
            ask(conn, f"insert into t select i, 0, repeat('x', 200) from generate_series(1, {ROWS}) i")
            ask(conn, "create index on t(a); create index on t(b, a)")
            ask(conn, "checkpoint")
        turn = 0
        for attempt in range(rounds * 6):
            if met == rounds:
                break
            conn, other = server.connect(), server.connect()
            ask(conn, "begin")
            ask(conn, f"update t set a = {turn + 1}")
            done = threading.Event()

            def commit():
                try:
                    ask(conn, "commit")
                    done.set()
                except (Gone, OSError, reopen.pgclient.ProtocolError):
                    pass

            work = threading.Thread(target=commit, daemon=True)
            work.start()
            time.sleep(.05 * attempt)
            ask(other, "checkpoint")
            inside = not done.is_set()
            server.stop()
            work.join(60)
            met += inside
            server.start()
            with server.connect() as conn:
                found = ask(conn, "select a, count(*) from t group by a")
                assert len(found) == 1 and int(found[0][1]) == ROWS, found
                got = int(found[0][0])
                assert got in (turn, turn + 1) and (got == turn + 1 or not done.is_set()), (got, turn, done.is_set())
                turn = got
            print(f"round {attempt + 1}: killed {'during' if inside else 'after'} the commit", flush=True)
        print(f"ok between ({met} within a commit)")
    finally:
        server.stop()
        shutil.rmtree(folder, ignore_errors=True)


if __name__ == "__main__":
    main(*map(int, sys.argv[1:]))
