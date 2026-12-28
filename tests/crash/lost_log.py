"""A log that has lost its end, or has a damaged byte in it, never gives a silent mixture of old and new.

    python3 -B tests/crash/lost_log.py [COPIES] [SEED]

RATTLED names the server. A server with a small pool changes rows all over a table, so that many changed pages are in
their files before the next checkpoint, and is killed. Copies of its data get a log that is cut off somewhere, or a
flipped bit in it. No server can bring back what was in the rest. But it has to show the state after one of the
transactions, whole, or say with XX001 that pages are newer than the log, once in its own messages too.

Copies with a whole log must never be refused: neither at once, nor after kills during recovery, nor after more
changes and another kill, with images of the tables and without.
"""
import os
import random
import shutil
import sys
import tempfile
import time
from pathlib import Path

import reopen
from group import ask

ROWS, STEPS = 30000, 50
TOLD = "has lost its end"


class Small(reopen.Server):
    def options(self):
        return ["--buffers", "128"]


def start(data, images):
    if images:
        os.environ.pop("RATTLEDB_SNAPSHOT_BYTES", None)
    else:
        os.environ["RATTLEDB_SNAPSHOT_BYTES"] = "0"
    return Small(data)


def marks(v):
    return sorted({v * k % 400 for k in (1, 7, 13, 31, 57)})


def step(conn, v):
    """Each transaction gives rows at about 100 places in the table the number `v`."""
    ask(conn, f"begin; update t set v = {v} where id % 400 in ({', '.join(map(str, marks(v)))}); insert into done values ({v}); commit")


def expected(v):
    rows = [0] * (ROWS + 1)
    for n in range(1, v + 1):
        at = set(marks(n))
        for i in range(1, ROWS + 1):
            if i % 400 in at:
                rows[i] = n
    return rows


def lsn(conn):
    high, low = str(ask(conn, "select pg_current_wal_lsn()")[0][0]).split("/")
    return (int(high, 16) << 32) + int(low, 16)


def said(server):
    return Path(server.log).read_text(errors="replace")


def look(server, states):
    """`whole` with the number of the last transaction, or `told`. Anything else is a failure."""
    try:
        conn = server.connect()
    except RuntimeError as e:
        assert "backup" in str(e) or TOLD in said(server), ("the server ended for another reason", said(server)[-600:])
        return "told", 0
    except reopen.pgclient.ServerError as e:
        assert e.fields.get("C") == "XX001", e
        return "told", 0
    try:
        found, errors = [], []
        for sql in ("select max(v) from done", "select id, v from t", "set enable_seqscan = off", "select id, v from t where id > 0 order by id"):
            r = conn.query(sql).results[-1]
            if r.error:
                assert r.error.get("C") == "XX001", (sql, r.error)
                errors.append(r.error)
            found.append(r.rows)
        if errors:
            assert all("backup" in e.get("H", "") for e in errors), errors
            assert said(server).count(TOLD) == 1, said(server)
            return "told", 0
        last = int(found[0][0][0] or 0)
        for rows in (found[1], found[3]):
            assert len(rows) == ROWS, f"{len(rows)} rows after transaction {last}"
            want = states.setdefault(last, None) or expected(last)
            states[last] = want
            wrong = [(int(i), int(v), want[int(i)]) for i, v in rows if want[int(i)] != int(v)]
            assert not wrong, f"MIXED: {len(wrong)} rows aren't as transaction {last} left them, such as {wrong[:3]}"
        assert TOLD not in said(server), said(server)
        return "whole", last
    finally:
        conn.close()


def harm(data, at, flip):
    """Cuts the log off at `at`, or flips a bit there."""
    for f in sorted(Path(data, "wal").iterdir()):
        if len(f.name) != 16:
            continue
        begin, size = int(f.name, 16), f.stat().st_size
        if flip:
            if begin <= at < begin + size:
                with f.open("r+b") as x:
                    x.seek(at - begin)
                    b = x.read(1)[0]
                    x.seek(at - begin)
                    x.write(bytes([b ^ 1 << at % 8]))
        elif begin >= at:
            f.unlink()
        elif begin + size > at:
            with f.open("r+b") as x:
                x.seek(at - begin)
                x.write(bytes(begin + size - at))


def main():
    copies = int(sys.argv[1]) if len(sys.argv) > 1 else 24
    seed = int(sys.argv[2]) if len(sys.argv) > 2 else random.randrange(1 << 30)
    rng = random.Random(seed)
    print("seed", seed, flush=True)
    folder = tempfile.mkdtemp(prefix="lost.", dir=os.environ.get("TEST_TMPDIR"))
    base, copy, states, server = folder + "/data", folder + "/copy", {}, None
    try:
        server = start(base, False)
        conn = server.connect()
        ask(conn, "create table t(id int primary key, v int, pad text); create table done(v int primary key)")
        ask(conn, f"insert into t select i, 0, repeat(md5(i::text), 6) from generate_series(1, {ROWS}) i")
        ask(conn, "checkpoint")
        begin = lsn(conn)
        for v in range(1, STEPS + 1):
            step(conn, v)
        end = lsn(conn)
        server.stop()

        def fresh():
            shutil.rmtree(copy, ignore_errors=True)
            shutil.copytree(base, copy)

        # What a whole log explains is never refused.
        for images in (True, False):
            fresh()
            last = STEPS
            for turn in range(3):
                for _ in range(rng.randrange(3)):
                    server = start(copy, images)
                    time.sleep(rng.random() * .3)
                    server.stop()
                server = start(copy, images)
                assert look(server, states) == ("whole", last), (images, turn, said(server))
                conn = server.connect()
                last += 1
                step(conn, last)
                server.stop()
        print("whole logs: never refused", flush=True)
        count = {}
        for n in range(copies):
            images, flip = n % 2 == 0, n % 4 >= 2
            fresh()
            at = rng.randrange(begin + 1, end)
            harm(copy, at, flip)
            server = start(copy, images)
            try:
                state, last = look(server, states)
            except AssertionError as e:
                raise AssertionError(("flipped" if flip else "cut", at, begin, end, images)) from e
            server.stop()
            what = ("flipped" if flip else "cut", state)
            count[what] = count.get(what, 0) + 1
        assert any(state == "told" for _, state in count), ("no copy had a page that is newer than its log", count)
        print("passed:", ", ".join(f"{a} and {b}: {n}" for (a, b), n in sorted(count.items())))
    finally:
        if server:
            server.stop()
        shutil.rmtree(folder, ignore_errors=True)


if __name__ == "__main__":
    main()
