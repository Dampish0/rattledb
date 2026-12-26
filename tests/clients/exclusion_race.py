"""Sessions fight for the same values under constraints: no value may be taken twice.

Usage: exclusion_race.py PORT [SECONDS]. Needs a disposable cluster. Each kind of
constraint gets its own table, for which SESSIONS sessions aim at the same value at
the same moment; two more commit counter values, which makes publishing a commit slower.
"""
import multiprocessing
from pathlib import Path
import sys
import time

sys.path.insert(0, str(Path(__file__).resolve().parent.parent / "e2e"))
import pgclient

SESSIONS, NOISE, RATE = 6, 2, 250
RANGE = "during int4range, exclude using gist (during with &&)"
# Name, columns, and what a session runs to take the value {k}; {s} is its number.
KINDS = [
    ("gist", RANGE, "insert into {t}(during) values (int4range({k}, {k} + 1))"),
    ("hash", "during int, exclude using hash (during with =)", "insert into {t}(during) values ({k})"),
    ("block", RANGE, "begin; insert into {t}(during) values (int4range({k}, {k} + 1)); commit"),
    ("moved", RANGE, "update {t} set during = int4range({k}, {k} + 1) where id = {s}"),
    ("late", RANGE + " deferrable initially deferred", "insert into {t}(during) values (int4range({k}, {k} + 1))"),
    ("plain", "during int unique", "insert into {t}(during) values ({k})"),
]


def connect(port):
    return pgclient.connect("127.0.0.1", port, timeout=60)


def ask(conn, sql):
    result = conn.query(sql)
    for r in result.results:
        assert not r.error, (sql, r.error)
    return result.results[-1].rows


def fight(port, table, sql, number, stop, out):
    won, lost, other, k = 0, 0, [], 0
    with connect(port) as conn:
        while time.time() < stop:
            k = max(k + 1, int(time.time() % 100000 * RATE))
            while time.time() % 100000 * RATE < k:
                time.sleep(.0001)
            errors = [r.error for r in conn.query(sql.format(t=table, k=k, s=number)).results if r.error]
            if errors:
                conn.query("rollback")
            if not errors:
                won += 1
            elif errors[0]["C"] in ("23P01", "23505", "40P01"):
                lost += 1
            else:
                other.append(errors[0])
    out.put((won, lost, other[:3]))


def noise(port, stop, out):
    with connect(port) as conn:
        while time.time() < stop:
            ask(conn, "select nextval('race_noise') from generate_series(1, 40)")
    out.put((0, 0, []))


def race(port, seconds, name, columns, sql):
    table = "race_" + name
    with connect(port) as conn:
        ask(conn, f"drop table if exists {table}; create table {table}(id serial, {columns})")
        if name == "moved":
            ask(conn, f"insert into {table}(during) select int4range(-n, -n + 1) from generate_series(1, {SESSIONS}) n")
        stop, out = time.time() + seconds, multiprocessing.Queue()
        work = [multiprocessing.Process(target=fight, args=(port, table, sql, n + 1, stop, out)) for n in range(SESSIONS)]
        work += [multiprocessing.Process(target=noise, args=(port, stop, out)) for _ in range(NOISE)]
        for p in work:
            p.start()
        results = [out.get(timeout=seconds + 90) for _ in work]
        for p in work:
            p.join()
        won, lost = sum(r[0] for r in results), sum(r[1] for r in results)
        other = [e for r in results for e in r[2]]
        rows, values = (int(v) for v in ask(conn, f"select count(*), count(distinct during) from {table}")[0])
        assert not other, (name, other)
        assert rows == values, f"{name}: {rows - values} of {values} values taken twice"
        assert rows == (SESSIONS if name == "moved" else won), (name, rows, won)
        assert won and lost, (name, won, lost, "nobody competed")
        ask(conn, f"drop table {table}")
    print("ok", name, won, "taken,", lost, "refused", flush=True)


def main():
    port, seconds = int(sys.argv[1]), float(sys.argv[2]) if len(sys.argv) > 2 else 4
    with connect(port) as conn:
        ask(conn, "drop sequence if exists race_noise; create sequence race_noise")
    for kind in KINDS:
        race(port, seconds, *kind)
    with connect(port) as conn:
        ask(conn, "drop sequence race_noise")
    print("ok exclusion_race")


if __name__ == "__main__":
    main()
