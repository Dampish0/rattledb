"""What small commits wait for while another session changes the schema or works on a large table.

    python3 -B tests/ops/gate.py [measure|check] [ROWS] [CASE...]

RATTLED names the server. Two databases, `one` and `two`. Small transactions run in `two`, and on a table of
their own in `one`, while a session in `one` runs a case. For each case it prints how long that took, and for
each side the longest wait and the commits per second. `check` uses a small table and fails if a side that
must go on had to wait longer than BAR, three times in a row: a session that keeps others out does so each
time, a machine that is busy with something else doesn't. The data is in TEST_TMPDIR.
"""
import os
from pathlib import Path
import shutil
import sys
import tempfile
import threading
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "crash"))
import reopen

# The longest wait that passes, in seconds. A loaded machine may take a while to run a thread again.
BAR = 1.0
# How often `check` runs a case that was late before it fails.
TRIES = 3
# How long an open transaction is idle before it ends.
IDLE = 1.5
ROLE = "gate_role"

# Name, what `one` runs before, the statements of the transaction, and whether other tables of `one` must go on.
# The open ones stay idle in the transaction after the last statement.
OPEN = [
    ("create table", "", "create table fresh(i int primary key)", True),
    ("drop table", "create table old(i int primary key)", "drop table old", True),
    ("alter table", "create table old(i int); insert into old select generate_series(1, 1000)", "alter table old alter i type bigint", True),
    ("create extension", "drop extension if exists hstore", "create extension hstore", False),
    ("drop extension", "create extension if not exists hstore", "drop extension hstore cascade", False),
    ("drop view", "create view seen as select 1 as one", "drop view seen", False),
    ("drop schema", "create schema inner_one; create table inner_one.t(i serial primary key)", "drop schema inner_one cascade", False),
    ("drop sequence", "create sequence counter", "drop sequence counter", False),
    ("alter sequence", "create sequence counter", "alter sequence counter increment by 5 restart 100", False),
    ("alter type", "create type mood as enum('a', 'b')", "alter type mood rename to moods", False),
    ("drop function", "create function f() returns int language sql as 'select 1'", "drop function f()", False),
    ("rename table", "create table old(i int primary key)", "alter table old rename to older", True),
    ("create cast", "create type box2 as (i int); create function c(box2) returns int language sql as 'select 1'",
     "create cast(box2 as int) with function c(box2)", False),
    ("routine", "create table old(i int)", "do $$ begin drop table old; create table old(j text); end $$", False),
    ("create role", f"drop role if exists {ROLE}", f"create role {ROLE}", None),
    ("reindex", "create table old(i int primary key); insert into old values (1)", "reindex table old", True),
    ("cluster", "create table old(i int primary key); insert into old values (1)", "cluster old using old_pkey", False),
]
# These run by themselves, on the large table. What they need before lets them do the same work again.
LONG = [
    # Those that follow have two indexes to make.
    ("create index", "drop index if exists big_v", "create index big_v on big(v)", True),
    ("reindex", "", "reindex table big", True),
    ("vacuum full", "", "vacuum full big", True),
    ("cluster", "", "cluster big using big_pkey", True),
    ("alter type", "alter table big alter v type int", "alter table big alter v type bigint", True),
    ("add column", "alter table big drop column if exists w", "alter table big add w int default (random() * 1000)::int", True),
    ("add check", "", "alter table big add check (v >= 0)", True),
    # These change every row, and give the table and its indexes new files (docs/locks.md).
    ("update", "create index if not exists big_v on big(v)", "update big set v = v + 1", True),
    ("update longer", "create index if not exists big_v on big(v)", "update big set pad = pad || ' that no longer fits'", True),
    ("merge", "create index if not exists big_v on big(v)", "merge into big b using (select generate_series(min(id), max(id)) as i from big) s on b.id = s.i"
     " when matched and b.id % 10 = 0 then delete when matched then update set v = b.v + 1", True),
    ("delete", "", "delete from big where id % 2 = 0", True),
    ("vacuum", "", "vacuum big", True),
]


def ask(conn, sql):
    for result in conn.query(sql):
        if result.error:
            raise RuntimeError(f"{sql[:120]}: {result.error['C']} {result.error['M']}")
    return result.rows


class Writers:
    """Sessions of one database that commit small transactions one after the other."""

    def __init__(self, port, database, count=2):
        self.stop, self.done, self.failed = False, [], []
        self.threads = [threading.Thread(target=self.work, args=(port, database, n), daemon=True) for n in range(count)]
        for t in self.threads:
            t.start()

    def work(self, port, database, me):
        try:
            with reopen.pgclient.connect("127.0.0.1", port, user="rattledb", database=database, timeout=900) as conn:
                n = 0
                while not self.stop:
                    n += 1
                    start = time.monotonic()
                    ask(conn, f"begin; update small set v = v + 1 where id = {me * 100 + n % 100}; insert into notes values ({me}, {n}); commit")
                    self.done.append((start, time.monotonic()))
        except Exception as e:
            self.failed.append(f"{database} {me}: {e}")

    def during(self, start, end):
        """The longest transaction that ran then, and how many ended per second."""
        for t in self.threads:
            assert t.is_alive() or self.stop, self.failed
        touched = [b - a for a, b in list(self.done) if b >= start and a <= end]
        ended = sum(1 for _, b in list(self.done) if start <= b <= end)
        return max(touched, default=float("inf")), ended / max(end - start, .001)

    def quit(self):
        self.stop = True
        for t in self.threads:
            t.join(120)
        assert not self.failed, self.failed


def prepare(conn, rows=0):
    ask(conn, "create table small(id int primary key, v int); insert into small select i, 0 from generate_series(0, 999) i;"
              "create table notes(s int, n int)")
    if rows:
        ask(conn, "create table big(id int primary key, v int, pad text)")
        for at in range(0, rows, 250000):
            ask(conn, f"insert into big select i, i % 1000, 'some text of a row ' || i from generate_series({at + 1}, {min(at + 250000, rows)}) i")


def one(server, case, rest, idle):
    """Run a case beside the writers, and return its line."""
    name, before, sql, _ = case
    with reopen.pgclient.connect("127.0.0.1", server.port, user="rattledb", database="one", timeout=900) as conn:
        if idle:
            # What an earlier case left would be in the way.
            ask(conn, "drop schema if exists work cascade")
            ask(conn, "create schema work")
            ask(conn, "set search_path = work, public")
        for part in filter(None, before.split("; ") if "$$" not in before else [before]):
            ask(conn, part)
        sides = [Writers(server.port, "one"), Writers(server.port, "two")]
        time.sleep(.5)
        start = time.monotonic()
        if idle:
            ask(conn, "begin")
        ask(conn, sql)
        took = time.monotonic() - start
        if idle:
            time.sleep(IDLE)
            ask(conn, "rollback" if rest else "commit")
        end = time.monotonic()
        # Whoever waited has ended by then.
        time.sleep(.5)
        measured = [side.during(start, end) for side in sides]
        for side in sides:
            side.quit()
    return took, measured


def main(mode="measure", rows="", *chosen):
    rows = int(rows or (200000 if mode == "check" else 2000000))
    folder = tempfile.mkdtemp(prefix="gate.", dir=os.environ.get("TEST_TMPDIR"))
    server = reopen.Server(folder + "/data")
    late = []
    try:
        with server.connect() as conn:
            ask(conn, "create database one")
            ask(conn, "create database two")
        for database, n in (("one", rows), ("two", 0)):
            with server.connect(database=database) as conn:
                prepare(conn, n)
        print(f"{'':24}{'took':>8}   {'one: longest':>13}{'commits/s':>11}   {'two: longest':>13}{'commits/s':>11}", flush=True)
        for kind, cases in (("open ", OPEN), ("", LONG)):
            for case in cases:
                if chosen and kind + case[0] not in chosen and kind.strip() not in chosen:
                    continue
                for _ in range(TRIES if mode == "check" else 1):
                    took, (here, there) = one(server, case, False, bool(kind))
                    print(f"{kind + case[0]:24}{took:8.2f}   {here[0]:13.3f}{here[1]:11.0f}   {there[0]:13.3f}{there[1]:11.0f}", flush=True)
                    if not (case[3] is not None and there[0] > BAR or case[3] and here[0] > BAR):
                        break
                else:
                    late.append(kind + case[0])
        if mode == "check":
            assert not late, f"others had to wait for: {', '.join(late)}"
            print("small commits went on beside every schema change")
    finally:
        server.stop()
        shutil.rmtree(folder, ignore_errors=True)


if __name__ == "__main__":
    main(*sys.argv[1:])
