"""pg_dump beside sessions that move units between tables and change definitions: every restore has to add up.

Usage: dump_busy.py PORT [ROUNDS]. Needs pg_dump and pg_restore 17; without them it only says so.
"""
import os
from pathlib import Path
import random
import shutil
import subprocess
import sys
import tempfile
import threading
import time

sys.path.insert(0, str(Path(__file__).resolve().parent.parent / "e2e"))
import pgclient

TABLES, ROWS = 6, 2000
# A plain dump, one with several workers that share a snapshot, and one that waits for a safe snapshot.
KINDS = [[], ["-j", "4"], ["-j", "3", "--serializable-deferrable"]]


def tool(name):
    known = "/usr/lib/postgresql/17/bin/" + name
    return known if os.path.exists(known) else shutil.which(name)


def ask(conn, sql):
    result = conn.query(sql)
    for r in result.results:
        assert not r.error, (sql, r.error)
    return result.results[-1].rows


def main():
    port, rounds = int(sys.argv[1]), int(sys.argv[2]) if len(sys.argv) > 2 else 3
    dump, restore = tool("pg_dump"), tool("pg_restore")
    if not dump or not restore:
        print("skipped, no pg_dump")
        return
    where = ["-h", "127.0.0.1", "-p", str(port), "-U", "rattledb"]
    connect = lambda database="rattledb": pgclient.connect("127.0.0.1", port, database=database, timeout=60)
    done, counts, problems = threading.Event(), {"moves": 0, "definitions": 0}, []

    def move(seed):
        pick = random.Random(seed)
        with connect() as conn:
            while not done.is_set():
                a, b = pick.sample(range(TABLES), 2)
                ask(conn, f"begin; update busy{a} set v=v-1 where k={pick.randint(1, ROWS)}; "
                          f"update busy{b} set v=v+1 where k={pick.randint(1, ROWS)}; commit")
                counts["moves"] += 1

    def define():
        with connect() as conn:
            while not done.is_set():
                ask(conn, "create table busy_other(a int); create index on busy_other(a)")
                ask(conn, "drop table busy_other")
                counts["definitions"] += 1
                done.wait(.2)

    def guarded(work, *args):
        try:
            work(*args)
        except Exception as exc:
            problems.append(repr(exc))

    with connect() as conn, tempfile.TemporaryDirectory(dir=os.getenv("TEST_TMPDIR")) as folder:
        for t in range(TABLES):
            ask(conn, f"create table busy{t}(k int primary key, v int not null, pad text); "
                      f"insert into busy{t} select g, 100, repeat('x', 100) from generate_series(1, {ROWS}) g")
        # Tables keep their names: pg_dump gives up on one that goes while it reads the catalog, as with PostgreSQL.
        threads = [threading.Thread(target=guarded, args=(move, n)) for n in range(3)]
        threads.append(threading.Thread(target=guarded, args=(define,)))
        for t in threads:
            t.start()
        slowest = 0
        try:
            for n in range(rounds):
                target, start = f"{folder}/{n}", time.monotonic()
                command = [dump, *where, "-d", "rattledb", "-Fd", "-t", "busy?", "-f", target, *KINDS[n % len(KINDS)]]
                r = subprocess.run(command, capture_output=True, text=True, timeout=60)
                assert r.returncode == 0, (KINDS[n % len(KINDS)], r.stderr)
                slowest = max(slowest, time.monotonic() - start)
                ask(conn, f"create database busy_back{n}")
                r = subprocess.run([restore, *where, "-d", f"busy_back{n}", "-j", "3", target], capture_output=True, text=True, timeout=60)
                assert r.returncode == 0, r.stderr
                with connect(f"busy_back{n}") as back:
                    total = " + ".join(f"(select sum(v) from busy{t})" for t in range(TABLES))
                    rows = " + ".join(f"(select count(*) from busy{t})" for t in range(TABLES))
                    assert ask(back, f"select {total}, {rows}") == [[str(TABLES * ROWS * 100), str(TABLES * ROWS)]], KINDS[n % len(KINDS)]
                ask(conn, f"drop database busy_back{n} with (force)")
        finally:
            done.set()
            for t in threads:
                t.join()
        assert not problems, problems[:3]
        ask(conn, "drop table " + ", ".join(f"busy{t}" for t in range(TABLES)))
    print(f"{rounds} dumps beside {counts['moves']} moves and {counts['definitions']} definitions add up, slowest {slowest:.1f} s")


if __name__ == "__main__":
    main()
