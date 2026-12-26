"""Change tables while other sessions write and read them.

python3 -B tests/isolation/alterations.py PORT [SECONDS]

Movers carry units between rows of four tables, so their sum never changes.
Migrators add and drop columns, change a type, make and drop indexes and
triggers, and replace a table by a copy, in transactions of one to three
steps. No unit and no inserted row may get lost, a statement has to work with
the columns that its transaction then finds in the catalog, and only a
deadlock may fail. It runs on PostgreSQL too.

The same goes for a partitioned table, whose partitions others create, attach,
detach and drop meanwhile. Every row has to end up in the partition that its
key belongs to, and to refer to a row that is there. A materialized view of it
is refreshed all the time, and always has to add up.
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
# The partitioned table: keys up to SLOTS*WIDTH, a partition for some slots
# and a default one for the rest.
SLOTS, WIDTH, PARTED, REFS = 6, 100, 30, 400
PART_SUM = "select sum(v), count(*) filter (where v<>0) from p"
counts, problems = {}, []


class Failed(Exception):
    pass


def ask(c, sql, also=()):
    """The last result of the statement; Failed if it may be tried again."""
    result = c.query(sql)
    for r in result:
        if r.error:
            if r.error["C"] in RETRY or r.error["C"] in also:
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


def part_move(c, rng, state):
    a, b, n = rng.randrange(PARTED), rng.randrange(PARTED), rng.randint(1, 5)
    # Some rows change to another partition with it. Whoever waits for such a
    # row gets 40001 from PostgreSQL, but finds no row here (docs/partitioning.md).
    # That isn't what this looks for, so nobody else writes meanwhile.
    key = f", k={rng.randrange(SLOTS * WIDTH)}" if rng.random() < .1 else ""
    if key:
        ask(c, "lock table p in exclusive mode")
    assert len(ask(c, f"update p set v=v-{n}{key} where id={a} returning id")) == 1, a
    assert len(ask(c, f"update p set v=v+{n} where id={b} returning id")) == 1, b


def part_insert(c, rng, state):
    key = next(state["keys"])
    ask(c, f"insert into p values({key},{rng.randrange(SLOTS * WIDTH)},0,{rng.randrange(REFS)})", ["23503"])
    state["new"].append(("p", key))


def part_read(c, rng, state):
    assert ask(c, "select sum(v) from p") == [[str(PARTED * UNITS)]], ask(c, PART_SUM)


def part_refer(c, rng, state):
    """What a row of any partition refers to stays."""
    key = rng.randrange(REFS)
    if ask(c, f"select 1 from pr where k={key}"):
        ask(c, f"delete from pr where k={key}", ["23503"])
    else:
        ask(c, f"insert into pr values({key})", ["23505"])


def part_refresh(c, rng, state):
    ask(c, f"refresh materialized view {rng.choice(['', 'concurrently'])} pm")
    part_stored(c, rng, state)


def part_stored(c, rng, state):
    """PostgreSQL's REFRESH misses the rows of a partition that it waited for."""
    got = ask(c, "select sum(v), count(*)-count(distinct id) from pm")
    assert not state["ours"] or got == [[str(PARTED * UNITS), "0"]], got


def part_migrate(c, rng, state):
    slot = rng.randrange(SLOTS)
    span = f"for values from ({slot * WIDTH}) to ({(slot + 1) * WIDTH})"
    inside = f"k>={slot * WIDTH} and k<{(slot + 1) * WIDTH}"
    # PostgreSQL's ATTACH lets a statement go on that doesn't know the new
    # partition yet, and that misses the rows which came with it.
    if not state["ours"] or rng.random() < .5:
        ask(c, "lock table p")
    held = ask(c, "select 1 from pg_inherits where inhparent='p'::regclass and "
                  f"inhrelid=to_regclass('p_{slot}')")
    # Without the lock another migrator can be faster: 42P01, 42P07, 42P17.
    late = ["42P01", "42P07", "42P17", "42710", "23505"]
    if held:
        ask(c, f"alter table p detach partition p_{slot}", late)
        if rng.random() < .4:
            ask(c, f"update p_{slot} set v=v+1 where v<>0; update p_{slot} set v=v-1 where v<>0")
            ask(c, f"alter table p attach partition p_{slot} {span}")
            count("step again")
        else:
            ask(c, f"insert into p select * from p_{slot}; drop table p_{slot}")
            count("step merge")
    elif rng.random() < .3:
        # Only without rows that belong there.
        ask(c, f"create table p_{slot} partition of p {span}", late + ["23514"])
        count("step create")
    else:
        ask(c, f"create table p_{slot}(id int, k int not null, v int not null, ref int, primary key(id,k))", late)
        ask(c, "lock table p_rest")
        ask(c, f"with d as (delete from p_rest where {inside} returning *) insert into p_{slot} select * from d")
        ask(c, f"alter table p attach partition p_{slot} {span}", late)
        count("step split")
    if rng.random() < .2:
        ask(c, "savepoint x")
        ask(c, "drop table if exists p_0")
        ask(c, "rollback to x")


def work(port, role, seed, until, state):
    rng = random.Random(seed)
    try:
        with pgclient.connect("127.0.0.1", port, timeout=30) as c:
            ask(c, "set deadlock_timeout='50ms'")
            state["ours"] = "rattleDB" in c.parameters["server_version"]
            kept = role in (read, part_read, part_stored, part_move, part_insert) and state["ours"]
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
                if role in (migrate, part_migrate):
                    time.sleep(rng.uniform(0, .02))
    except Exception as e:
        problems.append((role.__name__, repr(e)))


def check(c, states):
    assert ask(c, SUM) == [[str(TOTAL)]], ask(c, SUM)
    assert ask(c, PART_SUM.split(",")[0] + " from p") == [[str(PARTED * UNITS)]], ask(c, PART_SUM)
    for how in ("concurrently", ""):
        ask(c, f"refresh materialized view {how} pm")
        assert ask(c, "table pm order by id") == ask(c, "select id, v from p order by id"), how
    rows = {(t, k) for s in states for t, k in s["rows"]}
    parted = {int(k) for (k,) in ask(c, f"select id from p where id>={PARTED}")}
    assert parted == {k for t, k in rows if t == "p"}, len(parted)
    assert ask(c, "select count(*)-count(distinct id) from p") == [["0"]]
    rows = {r for r in rows if r[0] != "p"}
    held = {n for (n,) in ask(c, "select inhrelid::regclass::text from pg_inherits where inhparent='p'::regclass")}
    for name, key in ask(c, "select tableoid::regclass::text, k from p"):
        there = f"p_{int(key) // WIDTH}"
        assert name == (there if there in held else "p_rest"), (name, key, held)
    assert ask(c, "select count(*) from p where not exists (select from pr where pr.k=p.ref)") == [["0"]]
    for name in held:
        assert ask(c, f"select count(*) from p where tableoid='{name}'::regclass") == ask(c, f"select count(*) from {name}")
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
        clean = "drop materialized view if exists pm; " + "; ".join(f"drop table if exists {t}" for t in ["p", "pr", *(f"p_{s}" for s in range(SLOTS)),
                          *(f"m{t}" for t in range(TABLES))]) + "; drop function if exists m_keep()"
        ask(c, "set client_min_messages=error; " + clean)
        ask(c, "create function m_keep() returns trigger language plpgsql as $$ begin return new; end $$")
        for t in range(TABLES):
            ask(c, f"create table m{t}(k int primary key, v int not null); "
                   f"insert into m{t} select g, {UNITS} from generate_series(0,{ROWS - 1}) g; "
                   f"insert into m{t} select -g, 0 from generate_series(1,{IDLE}) g")
        ask(c, f"create table pr(k int primary key); insert into pr select g from generate_series(0,{REFS - 1}) g; "
               "create table p(id int, k int not null, v int not null, ref int references pr, primary key(id,k)) partition by range(k); "
               f"create table p_rest partition of p default; create table p_1 partition of p for values from ({WIDTH}) to ({2 * WIDTH}); "
               f"insert into p select g, g*7%{SLOTS * WIDTH}, {UNITS}, 0 from generate_series(0,{PARTED - 1}) g; "
               "create materialized view pm as select id, v from p; create unique index on pm(id)")
        roles = [move] * 4 + [insert] * 2 + [read] * 2 + [migrate] * 3 + [
            part_move] * 2 + [part_insert] * 2 + [part_read, part_refer] + [part_migrate] * 2 + [part_refresh] * 2 + [part_stored]
        step = len(roles)
        states = [{"rows": [], "new": [], "keys": iter(range(max(ROWS, PARTED) + n, 1 << 30, step))} for n in range(step)]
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
