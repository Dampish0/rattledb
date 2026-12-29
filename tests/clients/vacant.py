"""A database that has outgrown both the memory for images and the scratch
file: who reads nothing isn't stopped, who waits for its client keeps nobody
waiting, and every wait ends with statement_timeout, a cancel or the client.
That is so with a budget of 0. With a small one writers go side by side and
nobody waits to read (`writers`), also right after a start, a very large commit
or a very large rollback (`revived`).
It starts its own server, so it runs where rattled was built:

    python3 -B tests/clients/vacant.py [case ...]

RATTLEDB_BIN and RATTLEDB_PORT override the defaults."""
import os
from pathlib import Path
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tests/e2e"))
import pgclient

BIN = os.environ.get("RATTLEDB_BIN", str(ROOT / "bazel-bin/crates/rattled/rattled"))
PORT = int(os.environ.get("RATTLEDB_PORT", "26794"))
ROWS = 20000
# How long a statement may take that nobody should hold up.
SOON = 3


def connect(timeout=30):
    return pgclient.connect("127.0.0.1", PORT, user="rattledb", timeout=timeout)


def run(c, sql):
    r = c.query(sql).results[-1]
    assert r.error is None, (sql[:80], r.error)
    return r.rows


def one(c, sql):
    return run(c, sql)[0][0]


def state(c, sql):
    """The SQLSTATE that the last statement ends with."""
    e = c.query(sql).results[-1].error
    return e and e["C"]


class Waiting:
    """A statement of another client that has to wait."""

    def __init__(self, sql, before=()):
        self.c = connect()
        for s in before:
            run(self.c, s)
        self.pid = one(self.c, "SELECT pg_backend_pid()")
        self.state = self.rows = self.took = None
        self.thread = threading.Thread(target=self.go, args=(sql,), daemon=True)
        self.thread.start()

    def go(self, sql):
        began = time.monotonic()
        try:
            r = self.c.query(sql).results[-1]
            self.state, self.rows = r.error["C"] if r.error else "", r.rows
        except (OSError, pgclient.ProtocolError) as e:
            self.state = repr(e)
        self.took = time.monotonic() - began

    def end(self, limit=SOON):
        self.thread.join(limit)
        return self.state


def soon(sql, state="", before=()):
    w = Waiting(sql, before)
    got = w.end()
    assert got == state, f"{sql!r}: {'no answer' if got is None else got}"
    return w


ASIDE = ["SELECT 1", "SET work_mem = '8MB'", "SHOW work_mem", "SELECT now(), current_user, version() <> ''",
         "BEGIN; SELECT 1; COMMIT", "BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1; SAVEPOINT a; SELECT 2; ROLLBACK TO a; COMMIT",
         "SELECT count(*) FROM pg_stat_activity", "SELECT * FROM pg_locks", "SELECT setting FROM pg_settings WHERE name = 'port'",
         "SELECT count(*) FROM pg_class c JOIN pg_stat_user_tables s ON s.relid = c.oid", "SELECT sum(i) FROM generate_series(1, 3) i", "SELECT pg_is_in_recovery()", "DISCARD ALL", "LISTEN a", "VALUES (1)"]
# Changes of definitions. Those of what exists wait for transactions that have
# read, but not for one that has lost its snapshot by them.
DEFINING = ["CREATE TABLE new(a int)", "CREATE INDEX ON small(a)", "CREATE FUNCTION f() RETURNS int LANGUAGE sql AS 'SELECT 1'",
            "ANALYZE small", "VACUUM small"]
CHANGING = ["ALTER TABLE new ADD b int", "TRUNCATE small", "DROP TABLE new", "DROP FUNCTION f()"]
TOUCHING = ["SELECT v FROM big WHERE id = 7", "SELECT count(*) FROM big", "UPDATE big SET v = v WHERE id = 5",
            "INSERT INTO small VALUES (1)", "BEGIN; SELECT count(*) FROM small; COMMIT",
            "SELECT rows_of_big()", "COPY small TO '/dev/null'", "EXPLAIN SELECT * FROM big"]


def beside_reader(level, first):
    """Beside a transaction that has read and waits for its client."""
    a = connect()
    run(a, "DROP TABLE IF EXISTS new")
    run(a, "DROP FUNCTION IF EXISTS f()")
    run(a, f"BEGIN ISOLATION LEVEL {level}")
    run(a, first)
    for sql in ASIDE + TOUCHING + DEFINING + ([] if level == "READ COMMITTED" else CHANGING):
        soon(sql)
    return a


def read_committed():
    a = beside_reader("READ COMMITTED", "SELECT count(*) FROM big")
    before = one(a, "SELECT v FROM big WHERE id = 9")
    soon("UPDATE big SET v = v + 1 WHERE id = 9")
    assert one(a, "SELECT v FROM big WHERE id = 9") == str(int(before) + 1)
    run(a, "UPDATE big SET v = v + 1 WHERE id = 9")
    run(a, "COMMIT")
    assert one(a, "SELECT v FROM big WHERE id = 9") == str(int(before) + 2)


def repeatable_read(level="REPEATABLE READ"):
    a = beside_reader(level, "SELECT count(*) FROM big")
    # It has lost its snapshot, and says so instead of showing another one.
    r = a.query("SELECT count(*) FROM big").results[-1]
    assert r.error and r.error["C"] == "40001", r.error
    assert "snapshot" in r.error["D"], r.error
    assert state(a, "SELECT 1") == "25P02"
    run(a, "ROLLBACK")
    # Nobody has committed: it goes on, also as a writer.
    run(a, f"BEGIN ISOLATION LEVEL {level}")
    total = one(a, "SELECT sum(v) FROM big")
    time.sleep(0.4)
    soon("SELECT count(*) FROM big")
    assert one(a, "SELECT sum(v) FROM big") == total
    time.sleep(0.4)
    run(a, "UPDATE big SET v = v + 1 WHERE id = 3")
    assert one(a, "SELECT sum(v) FROM big") == str(int(total) + 1)
    run(a, "COMMIT")


def serializable():
    repeatable_read("SERIALIZABLE")
    # Write skew: at most one of two that read what the other one changes.
    run(connect(), "TRUNCATE small; INSERT INTO small VALUES (1), (2)")
    a, b = connect(), connect()
    for c in (a, b):
        run(c, "BEGIN ISOLATION LEVEL SERIALIZABLE")
        assert one(c, "SELECT count(*) FROM small") == "2"
        time.sleep(0.3)
    ends = [state(a, "DELETE FROM small WHERE a = 1; COMMIT"), state(b, "DELETE FROM small WHERE a = 2; COMMIT")]
    assert sorted(e or "" for e in ends) == ["", "40001"], ends
    run(b, "ROLLBACK")
    assert one(a, "SELECT count(*) FROM small") == "1"


def a_report():
    """Several statements without a pause see one state beside writers."""
    stop, failures = threading.Event(), []

    def write():
        c = connect()
        while not stop.is_set():
            r = c.query("BEGIN; UPDATE big SET v = v - 1 WHERE id = 1; UPDATE big SET v = v + 1 WHERE id = 2; COMMIT").results[-1]
            if r.error:
                failures.append(r.error)

    threads = [threading.Thread(target=write) for _ in range(3)]
    for t in threads:
        t.start()
    try:
        a = connect()
        for _ in range(40):
            run(a, "BEGIN ISOLATION LEVEL REPEATABLE READ")
            seen = {(one(a, "SELECT sum(v) FROM big"), str(run(a, "SELECT v FROM big WHERE id < 3"))) for _ in range(6)}
            run(a, "COMMIT")
            assert len(seen) == 1, seen
    finally:
        stop.set()
        for t in threads:
            t.join()
    assert not failures, failures[:2]


def beside_writer():
    """Beside a transaction that has written: who needs rows waits, and the
    wait ends with statement_timeout, a cancel and the end of the client."""
    a = connect()
    run(a, "BEGIN; UPDATE big SET v = v + 1 WHERE id = 1")
    for sql in ASIDE:
        soon(sql)
    limit = "SET statement_timeout = '400ms'"
    for sql in TOUCHING + DEFINING:
        soon(sql, "57014", [limit])
    soon("SET statement_timeout = '400ms'; SELECT count(*) FROM big", "57014")
    for sql in TOUCHING + DEFINING:
        w = Waiting(sql)
        time.sleep(0.2)
        assert w.state is None, (sql, w.state)
        assert one(connect(SOON), f"SELECT pg_cancel_backend({w.pid})") == "t"
        assert w.end() == "57014", (sql, w.state)
    gone = []
    for sql in TOUCHING:
        w = Waiting(sql)
        time.sleep(0.1)
        w.c.sock.shutdown(socket.SHUT_RDWR)
        gone.append(w.pid)
    deadline = time.monotonic() + 5
    count = f"SELECT count(*) FROM pg_stat_activity WHERE pid IN ({','.join(gone)})"
    while one(connect(SOON), count) != "0":
        assert time.monotonic() < deadline, "sessions of clients that have gone still wait"
        time.sleep(0.1)
    w = Waiting("SELECT v FROM big WHERE id = 1")
    time.sleep(0.2)
    run(a, "COMMIT")
    assert w.end() == "" and w.rows == run(a, "SELECT v FROM big WHERE id = 1")


def goes_on():
    """What a transaction keeps while others had the store."""
    a = connect()
    run(a, "CREATE TEMP TABLE mine(a int)")
    run(a, "INSERT INTO mine VALUES (1), (2)")
    run(a, "BEGIN")
    run(a, "SET LOCAL work_mem = '9MB'")
    run(a, "SELECT pg_advisory_xact_lock(77)")
    run(a, "SELECT count(*) FROM big")
    run(a, "SAVEPOINT s")
    run(a, "DECLARE c CURSOR FOR SELECT id, v FROM big ORDER BY id")
    run(a, "DECLARE d CURSOR FOR SELECT id FROM big")
    row = run(a, "FETCH 1 FROM c")
    run(a, "FETCH 1 FROM d")
    soon("UPDATE big SET v = v + 1 WHERE id IN (1, 2)")
    assert soon("SELECT pg_try_advisory_xact_lock(77)").rows == [["f"]]
    assert run(a, "FETCH 1 FROM c")[0] == ["2", run(a, "SELECT v - 1 FROM big WHERE id = 2")[0][0]]
    assert run(a, "SELECT sum(a) FROM mine") == [["3"]]
    run(a, "ROLLBACK TO s")
    assert one(a, "SHOW work_mem") == "9MB"
    soon("UPDATE big SET v = v - 1 WHERE id IN (1, 2)")
    assert run(a, "SELECT v FROM big WHERE id = 1")[0][0] == row[0][1]
    run(a, "DECLARE d CURSOR FOR SELECT id FROM big")
    run(a, "FETCH 1 FROM d")
    soon("UPDATE big SET v = v WHERE id IN (1, 2)")
    # The cursor's rows may be others by now.
    assert state(a, "DELETE FROM big WHERE CURRENT OF d") == "40001"
    run(a, "ROLLBACK TO s")
    run(a, "INSERT INTO small VALUES (77)")
    run(a, "ROLLBACK TO s")
    run(a, "COMMIT")
    assert one(a, "SELECT count(*) FROM small WHERE a = 77") == "0"
    assert soon("SELECT pg_try_advisory_xact_lock(77)").rows == [["t"]]


def locks():
    """Row locks and LOCK TABLE hold as long as the transaction."""
    a = connect()
    run(a, "BEGIN")
    run(a, "SELECT * FROM big WHERE id = 4 FOR UPDATE")
    time.sleep(0.3)
    soon("UPDATE big SET v = v + 1 WHERE id = 4", "57014", ["SET statement_timeout = '400ms'"])
    run(a, "COMMIT")
    run(a, "BEGIN ISOLATION LEVEL REPEATABLE READ")
    run(a, "LOCK TABLE big IN ACCESS SHARE MODE")
    total = one(a, "SELECT sum(v) FROM big")
    time.sleep(0.4)
    w = Waiting("UPDATE big SET v = v + 1 WHERE id = 4")
    time.sleep(0.2)
    # A dump: it keeps the store, and so its snapshot.
    assert one(a, "SELECT sum(v) FROM big") == total
    run(a, "COMMIT")
    assert w.end() == ""


def message(kind, body):
    return kind + struct.pack(">I", len(body) + 4) + body


def slow_clients():
    """A client that sends no rows for COPY, and one that takes none."""
    a = connect()
    a.sock.sendall(message(b"Q", b"COPY small FROM STDIN\0"))
    time.sleep(0.3)
    for sql in ASIDE + TOUCHING:
        soon(sql)
    before = int(one(connect(), "SELECT count(*) FROM small"))
    a.sock.sendall(message(b"d", b"5\n6\n") + message(b"c", b""))
    time.sleep(0.5)
    assert one(connect(), "SELECT count(*) FROM small") == str(before + 2)
    b = connect()
    b.sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4096)
    b.sock.sendall(message(b"Q", b"SELECT repeat(t, 10) FROM big\0"))
    time.sleep(0.5)
    soon("UPDATE big SET v = v WHERE id = 5")
    b.sock.close()


def writers():
    """Transactions that write are open at once, and wait only for the same rows
    and keys, with the results that PostgreSQL has."""
    run(connect(), "UPDATE big SET v = v WHERE id = 1")
    a, b = connect(), connect()
    before = int(one(a, "SELECT v FROM big WHERE id = 1"))
    # Others don't see what is not committed, and don't wait for it.
    run(a, "BEGIN; UPDATE big SET v = v + 1 WHERE id = 1; INSERT INTO small VALUES (500)")
    for sql in ASIDE + [s for s in TOUCHING if s.startswith(("SELECT", "UPDATE", "INSERT", "BEGIN", "EXPLAIN"))]:
        soon(sql)
    assert one(b, "SELECT v FROM big WHERE id = 1") == str(before)
    # The second one goes on with the row as the first one leaves it.
    w = Waiting("UPDATE big SET v = v + 10 WHERE id = 1 RETURNING v")
    none = Waiting(f"UPDATE big SET t = 'none' WHERE id = 1 AND v = {before}")
    time.sleep(0.3)
    assert w.state is None and none.state is None, (w.state, none.state)
    run(a, "COMMIT")
    assert w.end() == "" and none.end() == ""
    assert w.rows == [[str(before + 11)]], w.rows
    assert one(b, "SELECT v FROM big WHERE id = 1 AND t <> 'none'") == str(before + 11)
    # A key that an open transaction has inserted, and one that it gives back.
    for end, state_, there in (("COMMIT", "23505", "5"), ("ROLLBACK", "", "6")):
        run(a, "BEGIN; INSERT INTO big VALUES (90000, 5, 'a')")
        w = Waiting("INSERT INTO big VALUES (90000, 6, 'b')")
        time.sleep(0.2)
        assert w.state is None, w.state
        run(a, end)
        assert w.end() == state_, w.state
        assert one(b, "SELECT v FROM big WHERE id = 90000") == there
        run(b, "DELETE FROM big WHERE id = 90000")
    # A savepoint gives back what came after it.
    run(a, "BEGIN; UPDATE big SET v = v WHERE id = 10; SAVEPOINT s; UPDATE big SET v = v WHERE id = 11")
    run(a, "ROLLBACK TO s")
    soon("UPDATE big SET v = v WHERE id = 11")
    soon("UPDATE big SET v = v WHERE id = 10", "57014", ["SET statement_timeout = '400ms'"])
    run(a, "COMMIT")
    # A snapshot stays, and what has changed since can't be written with it.
    run(a, "BEGIN ISOLATION LEVEL REPEATABLE READ")
    total = one(a, "SELECT sum(v) FROM big")
    soon("UPDATE big SET v = v + 1 WHERE id IN (12, 13)")
    time.sleep(0.4)
    assert one(a, "SELECT sum(v) FROM big") == total
    run(a, "UPDATE big SET v = v WHERE id = 14")
    assert state(a, "UPDATE big SET v = v WHERE id = 12") == "40001"
    run(a, "ROLLBACK")
    # Each has what the other one wants.
    run(b, "BEGIN; UPDATE big SET v = v WHERE id = 21")
    w = Waiting("UPDATE big SET v = v WHERE id = 21", ["BEGIN", "UPDATE big SET v = v WHERE id = 22"])
    time.sleep(0.2)
    assert w.state is None, w.state
    ends = [state(b, "UPDATE big SET v = v WHERE id = 22")]
    if ends[0]:
        run(b, "ROLLBACK")
    else:
        run(b, "COMMIT")
    ends.append(w.end())
    assert sorted(e or "" for e in ends) == ["", "40P01"], ends
    w.c.close()
    # A client that goes leaves nothing behind.
    b = connect()
    run(b, "BEGIN; UPDATE big SET v = -1 WHERE id = 23")
    b.sock.close()
    soon("UPDATE big SET v = v WHERE id = 23 AND v <> -1")
    # A transaction is prepared beside one that writes, and keeps its rows.
    b = connect()
    run(b, "BEGIN; UPDATE big SET v = v WHERE id = 31")
    was = int(one(a, "SELECT v FROM big WHERE id = 30"))
    run(a, "BEGIN; UPDATE big SET v = v + 1 WHERE id = 30; PREPARE TRANSACTION 'p'")
    assert one(b, "SELECT v FROM big WHERE id = 30") == str(was)
    soon("UPDATE big SET v = v WHERE id = 30", "57014", ["SET statement_timeout = '400ms'"])
    run(a, "COMMIT PREPARED 'p'")
    assert one(b, "SELECT v FROM big WHERE id = 30") == str(was + 1)
    run(b, "COMMIT")
    # The crash that comes now takes only what is not committed.
    run(a, "BEGIN; DELETE FROM big WHERE id < 100")
    soon("UPDATE big SET v = v WHERE id = 200")


def refused():
    """A PREPARE that is refused is no more than a rollback."""
    a = connect()
    for first in ("INSERT INTO small VALUES (600)", "CREATE TABLE more(a int)", "CREATE ROLE more"):
        run(a, "BEGIN; " + first)
        assert state(a, "PREPARE TRANSACTION 'p'") == "55000", first
        soon("SELECT count(*) FROM big")
        soon("UPDATE big SET v = v WHERE id = 1")
    assert one(a, "SELECT count(*) FROM small WHERE a = 600") == "0"


def revived():
    """Nobody waits for an open transaction of few rows, whatever came before it."""
    def idle(after, rows=ROWS):
        a = connect()
        run(a, "BEGIN; INSERT INTO small SELECT 700 FROM generate_series(1, 100)")
        w = soon("SELECT count(*) FROM big")
        assert w.rows == [[str(rows)]], (after, w.rows)
        soon("UPDATE big SET v = v WHERE id = 5")
        soon("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT count(*) FROM small; COMMIT")
        run(a, "ROLLBACK")
        a.close()

    more = "INSERT INTO big SELECT i, i, repeat('y', 200) FROM generate_series(100001, 130000) i"
    idle("a start")
    c = connect()
    run(c, more)
    idle("a large commit", ROWS + 30000)
    run(c, "DELETE FROM big WHERE id > 100000")
    idle("a large delete")
    run(c, "BEGIN; " + more)
    run(c, "ROLLBACK")
    idle("a large rollback")
    run(c, "BEGIN; " + more + "; ROLLBACK")
    run(a := connect(), "BEGIN")
    soon("SELECT count(*) FROM big")
    run(a, "ROLLBACK")
    # The rows that somebody has locked stay locked, whatever is made anew.
    a = connect()
    run(a, "BEGIN; SELECT * FROM big WHERE id = 7 FOR UPDATE")
    limit = ["SET statement_timeout = '400ms'"]
    for sql in (more, "UPDATE big SET v = v WHERE id = 7"):
        soon(sql, "57014", limit)
    soon("SELECT count(*) FROM big")
    soon("UPDATE big SET v = v WHERE id = 7", "57014", limit)
    run(a, "COMMIT")
    soon("UPDATE big SET v = v WHERE id = 7")


def current_of():
    """A cursor's row stays the same one wherever its own transaction moves it."""
    r = subprocess.run([sys.executable, "-B", str(ROOT / "tests/e2e/run.py"), "--check", "--server", f"127.0.0.1:{PORT}",
                        "current_of_moves"], stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=120)
    assert r.returncode == 0, r.stdout.decode(errors="replace")[-400:]


# With 1 MiB the snapshots read the store, without a budget there are none.
SMALL, NONE = 1 << 20, 0
CASES = [(writers, SMALL), (revived, SMALL), (current_of, SMALL), (refused, SMALL), (a_report, SMALL),
         (current_of, NONE), (refused, NONE), (read_committed, NONE), (repeatable_read, NONE), (serializable, NONE),
         (a_report, NONE), (beside_writer, NONE), (goes_on, NONE), (locks, NONE), (slow_clients, NONE)]


def start(data, log, prepared=0, budget=SMALL):
    env = dict(os.environ, RATTLEDB_SNAPSHOT_BYTES=str(budget), RATTLEDB_SNAPSHOT_SCRATCH_BYTES=str(budget))
    server = subprocess.Popen([BIN, "--data", str(data), "--listen", f"127.0.0.1:{PORT}",
                               "--max-prepared-transactions", str(prepared)],
                              stdin=subprocess.DEVNULL, stdout=log, stderr=log, env=env)
    for _ in range(600):
        try:
            connect().close()
            return server
        except (OSError, pgclient.ProtocolError):
            assert server.poll() is None, "the server ended"
            time.sleep(0.1)
    raise AssertionError("the server doesn't answer")


def main(names):
    failed = 0
    with tempfile.TemporaryDirectory(dir=os.environ.get("TEST_TMPDIR")) as name:
        work, server = Path(name), None
        with open(work / "log", "wb") as log:
            try:
                server = start(work / "data", log)
                c = connect()
                run(c, "CREATE TABLE big(id int PRIMARY KEY, v int, t text)")
                run(c, f"INSERT INTO big SELECT i, i, repeat('x', 200) FROM generate_series(1, {ROWS}) i")
                run(c, "CREATE TABLE small(a int)")
                run(c, "CREATE FUNCTION rows_of_big() RETURNS bigint LANGUAGE plpgsql AS 'BEGIN RETURN (SELECT count(*) FROM big); END'")
                total = None
                for case, budget in CASES:
                    if names and case.__name__ not in names:
                        continue
                    # What one leaves behind is no matter for the next one, nor is a crash.
                    server.kill()
                    server.wait()
                    server = start(work / "data", log, 4 if case is writers else 0, budget)
                    began = time.monotonic()
                    try:
                        case()
                        assert server.poll() is None, "the server ended"
                        print(f"ok   {case.__name__} {budget >> 10} kB {time.monotonic() - began:.1f}s", flush=True)
                    except (AssertionError, OSError, pgclient.ProtocolError) as e:
                        failed += 1
                        print(f"FAIL {case.__name__} {budget >> 10} kB: {e!r}"[:600], flush=True)
                        if server.poll() is not None:
                            server = start(work / "data", log)
                server.kill()
                server.wait()
                server = start(work / "data", log)
                c = connect()
                total = one(c, "SELECT count(*) FROM big")
                assert total == str(ROWS), total
                assert one(c, "SELECT count(*) FROM (SELECT id FROM big ORDER BY id) q") == total
                server.send_signal(signal.SIGTERM)
                assert server.wait(60) == 0
            except BaseException:
                print((work / "log").read_text(errors="replace")[-3000:], file=sys.stderr)
                raise
            finally:
                if server and server.poll() is None:
                    server.kill()
    return failed


if __name__ == "__main__":
    sys.exit(1 if main(sys.argv[1:]) else 0)
