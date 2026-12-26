"""Change tables while other sessions write and read them.

python3 -B tests/isolation/alterations.py PORT [SECONDS]

Movers carry units between rows of four tables, so their sum never changes.
Migrators add and drop columns, change a type, make and drop indexes and
triggers, and replace a table by a copy, in transactions of one to three
steps. No unit and no inserted row may get lost, a statement has to work with
the columns that its transaction then finds in the catalog, and only a
deadlock may fail. It runs on PostgreSQL too.
"""
import os
from pathlib import Path
import random
import sys
import threading
import time

sys.path.insert(0, str(Path(__file__).resolve().parent.parent / "e2e"))
import pgclient

TABLES, ROWS, UNITS = 4, 12, 100
# Rows with keys below 0 and no units: on one page, no row ever has to move.
IDLE = 400
TOTAL = TABLES * ROWS * UNITS
SUM = "select " + " + ".join(f"(select sum(v) from m{n})" for n in range(TABLES))
RETRY = ("40P01", "40001")
counts, problems = {}, []


class Failed(Exception):
    pass


def ask(c, sql):
    """The last result of the statement; Failed if it may be tried again."""
    result = c.query(sql)
    for r in result:
        if r.error:
            if r.error["C"] in RETRY:
                raise Failed(r.error["C"])
            raise AssertionError((sql, r.error["C"], r.error["M"]))
    return result[-1].rows if result else []


def count(what):
    counts[what] = counts.get(what, 0) + 1


def columns(c, table):
    return [r[0] for r in ask(c, f"select attname from pg_attribute where attrelid='{table}'::regclass "
                                 "and attnum>0 and not attisdropped order by attnum")]


def move(c, rng, state):
    a, b = rng.randrange(TABLES), rng.randrange(TABLES)
    n = rng.randint(1, 5)
    got = c.query(f"update m{a} set v=v-{n} where k={rng.randrange(ROWS)} returning *")[0]
    if got.error:
        raise Failed(got.error["C"]) if got.error["C"] in RETRY else AssertionError((a, got.error))
    assert len(got.rows) == 1, (a, got.rows)
    # The table is locked now, so its columns can't have changed since.
    assert len(got.rows[0]) == len(columns(c, f"m{a}")), (a, got.rows, columns(c, f"m{a}"))
    for name, value in zip(columns(c, f"m{a}"), got.rows[0]):
        assert name[0] != "c" or value == name[1:], (a, name, value)
    ask(c, f"update m{b} set v=v+{n} where k={rng.randrange(ROWS)}")


def insert(c, rng, state):
    table, key = rng.randrange(TABLES), next(state["keys"])
    ask(c, f"insert into m{table}(k,v) values({key},0)")
    state["new"].append((table, key))


def read(c, rng, state):
    assert ask(c, SUM) == [[str(TOTAL)]], ask(c, SUM)


def migrate(c, rng, state):
    for _ in range(rng.randint(1, 3)):
        t = f"m{rng.randrange(TABLES)}"
        stamp = next(state["keys"])
        kind = rng.choice(["add", "add", "drop", "type", "index", "unindex", "trigger", "copy", "savepoint"])
        if kind == "savepoint":
            ask(c, "savepoint x")
            ask(c, f"alter table {t} drop column v")
            ask(c, "rollback to x")
        elif kind == "add":
            volatile = f"(random()*0)::int+{stamp}" if rng.random() < .3 else str(stamp)
            ask(c, f"alter table {t} add column c{stamp} int not null default {volatile}")
        elif kind == "type":
            ask(c, f"alter table {t} alter column v type {rng.choice(['int', 'bigint'])}")
        elif kind == "index":
            unique, key = rng.choice([("unique ", "k,v"), ("", "v")])
            ask(c, f"create {unique}index i{stamp} on {t}({key})")
        elif kind == "copy":
            ask(c, f"lock table {t}")
            ask(c, f"create table n{stamp}(k int primary key, v int not null)")
            ask(c, f"insert into n{stamp} select k,v from {t}")
            ask(c, f"drop table {t}")
            ask(c, f"alter table n{stamp} rename to {t}")
        else:
            # What there is to drop is known once the table is locked.
            ask(c, f"lock table {t}")
            if kind == "drop":
                for name in [n for n in columns(c, t) if n[0] == "c"][:2]:
                    ask(c, f"alter table {t} drop column {name}")
            elif kind == "unindex":
                for (name,) in ask(c, f"select indexname from pg_indexes where tablename='{t}' and indexname like 'i%'"):
                    ask(c, f"drop index {name}")
            elif ask(c, f"select 1 from pg_trigger where tgrelid='{t}'::regclass and not tgisinternal"):
                ask(c, f"drop trigger keep on {t}")
            else:
                ask(c, f"create trigger keep before insert or update on {t} for each row execute function m_keep()")
        count("step " + kind)


def work(port, role, seed, until, state):
    rng = random.Random(seed)
    try:
        with pgclient.connect("127.0.0.1", port, timeout=30) as c:
            ask(c, "set deadlock_timeout='50ms'")
            kept = role is read and "rattleDB" in c.parameters["server_version"]
            while time.monotonic() < until and not problems:
                # PostgreSQL's rewrites look empty to an older snapshot.
                level = " isolation level repeatable read" if kept and rng.random() < .5 else ""
                state["new"] = []
                try:
                    ask(c, "begin" + level)
                    for _ in range(rng.randint(1, 3)):
                        role(c, rng, state)
                    if rng.random() < .15:
                        ask(c, "rollback")
                        continue
                    ask(c, "commit")
                    state["rows"] += state["new"]
                    count(role.__name__)
                except Failed as e:
                    ask(c, "rollback")
                    count(f"{role.__name__} {e}")
                if role is migrate:
                    time.sleep(rng.uniform(0, .02))
    except Exception as e:
        problems.append((role.__name__, repr(e)))


def check(c, states):
    assert ask(c, SUM) == [[str(TOTAL)]], ask(c, SUM)
    rows = {(t, k) for s in states for t, k in s["rows"]}
    found = {(t, int(k)) for t in range(TABLES) for (k,) in ask(c, f"select k from m{t} where k>={ROWS}")}
    assert rows == found, (len(rows), len(found), sorted(rows ^ found)[:9])
    for t in range(TABLES):
        for name in columns(c, f"m{t}")[2:]:
            assert ask(c, f"select count(*) from m{t} where {name} is distinct from {name[1:]}") == [["0"]], (t, name)
        plain = ask(c, f"set enable_indexscan=off; set enable_bitmapscan=off; select k,v from m{t} order by k,v")
        ask(c, "reset enable_indexscan; reset enable_bitmapscan; set enable_seqscan=off")
        assert plain == ask(c, f"select k,v from m{t} where k>{-1 - IDLE} order by k,v"), t
        assert len({r[0] for r in plain if int(r[0]) < 0}) == IDLE, t
        for v in {r[1] for r in plain}:
            assert ask(c, f"select count(*) from m{t} where v={v}") == [[str(sum(r[1] == v for r in plain))]], (t, v)
        ask(c, "reset enable_seqscan")


def main():
    port, seconds = int(sys.argv[1]), float(sys.argv[2]) if len(sys.argv) > 2 else 20
    seed = int(os.environ.get("RATTLEDB_SEED", random.randrange(1 << 30)))
    print("seed", seed, flush=True)
    with pgclient.connect("127.0.0.1", port, timeout=30) as c:
        clean = "; ".join(f"drop table if exists m{t}" for t in range(TABLES)) + "; drop function if exists m_keep()"
        ask(c, "set client_min_messages=error; " + clean)
        ask(c, "create function m_keep() returns trigger language plpgsql as $$ begin return new; end $$")
        for t in range(TABLES):
            ask(c, f"create table m{t}(k int primary key, v int not null); "
                   f"insert into m{t} select g, {UNITS} from generate_series(0,{ROWS - 1}) g; "
                   f"insert into m{t} select -g, 0 from generate_series(1,{IDLE}) g")
        roles = [move] * 4 + [insert] * 2 + [read] * 2 + [migrate] * 3
        step = len(roles)
        states = [{"rows": [], "new": [], "keys": iter(range(ROWS + n, 1 << 30, step))} for n in range(step)]
        until = time.monotonic() + seconds
        threads = [threading.Thread(target=work, args=(port, role, seed + n, until, states[n])) for n, role in enumerate(roles)]
        for t in threads:
            t.start()
        for t in threads:
            t.join()
        print(", ".join(f"{k} {v}" for k, v in sorted(counts.items())))
        assert not problems, problems[:3]
        check(c, states)
        assert all(counts.get(r.__name__, 0) > 5 for r in roles), counts
        ask(c, clean)
    print("no unit and no row lost")


if __name__ == "__main__":
    main()
