"""Load overlapping keys from many sessions at once.

python3 -B tests/isolation/loads.py PORT [SECONDS]

Every load brings a range of keys in rising order, with COPY or INSERT ...
SELECT, so two of them never wait for each other: a load either goes in whole
or finds one key taken (23505). Others delete whole loads or a few of their
rows. At the end the table holds exactly the rows whose transactions
committed, and each index has them all. It runs on PostgreSQL too.
"""
import os
from pathlib import Path
import random
import sys
import threading
import time

sys.path.insert(0, str(Path(__file__).resolve().parent.parent / "e2e"))
import pgclient

KEYS = 6000
counts, problems, lock = {}, [], threading.Lock()


def count(what):
    with lock:
        counts[what] = counts.get(what, 0) + 1


def ask(c, sql, allowed=()):
    r = c.query(sql).results[-1]
    if r.error is None:
        return r.rows
    assert r.error["C"] in allowed, (sql, r.error)
    return None


def copy(c, rows, allowed):
    """COPY FROM STDIN: whether the rows went in."""
    c._send(b"Q", b"copy loaded from stdin\0")
    kind, body = c._read_message()
    while kind not in ("G", "E"):
        kind, body = c._read_message()
    error = None
    if kind == "E":
        error = pgclient._fields(body)
    else:
        data = "".join(f"{k}\t{who}\tn{k}\n" for k, who in rows).encode()
        for at in range(0, len(data), 30000):
            c._send(b"d", data[at:at + 30000])
        c._send(b"c", b"")
    while kind != "Z":
        kind, body = c._read_message()
        if kind == "E":
            error = pgclient._fields(body)
    assert error is None or error["C"] in allowed, error
    return error is None


def load(c, rng, me):
    """What this transaction adds, or nothing if it failed."""
    first, step = rng.randrange(KEYS), rng.choice([1, 1, 2, 7])
    keys = range(first, min(first + step * rng.choice([1, 40, 900, 1500, 2600]), KEYS), step)
    if rng.random() < .5:
        done = copy(c, [(k, me) for k in keys], ("23505",))
    else:
        done = ask(c, f"insert into loaded select k, {me}, 'n' || k from generate_series({keys[0]}, {keys[-1]}, {step}) k", ("23505",)) is not None
    count("loads" if done else "duplicates")
    return set(keys) if done else None


def work(port, seed, until, kept):
    rng = random.Random(seed)
    try:
        with pgclient.connect("127.0.0.1", port, timeout=60) as c:
            ask(c, "set deadlock_timeout = '100ms'")
            n = 0
            while time.monotonic() < until and not problems:
                n += 1
                me = seed % 100 * 1_000_000 + n
                block = rng.random() < .5
                if block:
                    ask(c, "begin")
                mine = load(c, rng, me)
                if block and mine and rng.random() < .5:
                    # A part of it goes again, and what a savepoint undoes.
                    ask(c, f"delete from loaded where who = {me} and k % 5 = 0")
                    mine = {k for k in mine if k % 5}
                    ask(c, "savepoint s")
                    ask(c, f"update loaded set tag = tag || 'x' where who = {me}")
                    ask(c, "rollback to s")
                if block:
                    if mine is None or rng.random() < .2:
                        ask(c, "rollback")
                        mine = None
                    else:
                        ask(c, "commit")
                if mine:
                    if rng.random() < .8:
                        ask(c, f"delete from loaded where who = {me}")
                        count("deletes")
                    else:
                        with lock:
                            kept.append((me, mine))
                if len(kept) > 4:
                    with lock:
                        gone = kept.pop(0) if len(kept) > 4 else None
                    if gone:
                        ask(c, f"delete from loaded where who = {gone[0]}")
    except Exception as e:
        problems.append(repr(e)[:600])


def main():
    port, seconds = int(sys.argv[1]), float(sys.argv[2]) if len(sys.argv) > 2 else 15
    seed = int(os.environ.get("RATTLEDB_SEED", random.randrange(1 << 20))) * 100
    print("seed", seed // 100, flush=True)
    kept = []
    with pgclient.connect("127.0.0.1", port, timeout=60) as c:
        ask(c, "set client_min_messages = error; drop table if exists loaded")
        ask(c, "create table loaded(k int primary key, who int not null, tag text unique); create index on loaded(who)")
        until = time.monotonic() + seconds
        threads = [threading.Thread(target=work, args=(port, seed + n, until, kept)) for n in range(8)]
        for t in threads:
            t.start()
        for t in threads:
            t.join()
        print(", ".join(f"{k} {v}" for k, v in sorted(counts.items())))
        assert not problems, problems[:3]
        expected = sorted([str(k), str(who), f"n{k}"] for who, keys in kept for k in keys)
        for off in ("indexscan = off; set enable_bitmapscan", "seqscan"):
            ask(c, f"set enable_{off} = off")
            found = sorted(list(r) for r in ask(c, "select k, who, tag from loaded where k >= 0"))
            assert found == expected, (off, len(found), len(expected))
            for who, keys in kept:
                assert ask(c, f"select count(*) from loaded where who = {who}") == [[str(len(keys))]], who
            assert ask(c, "select count(*) from loaded where tag >= ''") == [[str(len(expected))]]
            ask(c, "reset all")
        assert all(counts.get(k, 0) > 5 for k in ("loads", "duplicates", "deletes")), counts
        ask(c, "drop table loaded")
    print("every load went in whole or not at all")


if __name__ == "__main__":
    main()
