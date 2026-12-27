"""A server that is killed during a long commit, right after a CHECKPOINT beside it, starts again.

    python3 -B tests/crash/between.py [ROUNDS]

RATTLED names the server. The first part of the log is gone by then, so what recovery needs to take the open
transaction back must be found from the checkpoint on. Its rows must not be there, and all others must.
"""
import os
import shutil
import sys
import tempfile
import threading
import time

import reopen
from group import Gone, ask

ROWS = 150000


def main(rounds=3):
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
