"""Kill the server while sessions change the schema, with small and large definitions.

TEST_TMPDIR=... python3 -B tests/crash/definitions.py [rounds]

Four sessions each own a schema. A transaction replaces, drops or creates up
to three objects in it, whose definitions take one to twelve rows of the
system heap. Tables become partitions of one that is there all the time, and
partitions tables. A materialized view is refreshed whenever the rows of that
table change. After each kill every schema must be exactly as the last
answered COMMIT left it, or as a COMMIT that got no answer would have.

Beside them one session makes and drops an index with CONCURRENTLY while two
others change the rows of its table. After each kill that index is whole or
absent, and holds exactly the table's rows.
"""
from concurrent.futures import ThreadPoolExecutor
import os
from pathlib import Path
import random
import signal
import sys
import tempfile
import time

from server import connect, pgclient, query, server

CLIENTS = 4
OBJECTS = 6
ROWS = 3000
SIZES = [10, 500, 7900, 8100, 8200, 16500, 70000, 90000]
LOST = (OSError, pgclient.ProtocolError)


def text(stamp, size):
    return f"{stamp}:" + "x" * size


def drop(k, old):
    return {"function": f"drop function o{k}()", "view": f"drop view o{k}"}.get(old[0], f"drop table o{k}")


def span(k):
    return f"for values from ({k * 10}) to ({k * 10 + 10})"


def turn(k, old):
    """Make a partition of a table, or the other way around."""
    if old[0] == "partition":
        return f"alter table base detach partition o{k}", ("table", *old[1:])
    return f"alter table base attach partition o{k} {span(k)}", ("partition", *old[1:])


def create(k, new):
    """The statements that make one object, with what hangs on it."""
    kind, stamp, size = new
    value = text(stamp, size)
    if kind == "function":
        return [f"create or replace function o{k}() returns text language sql as $$select '{value}'::text$$",
                f"comment on function o{k}() is '{stamp}'", f"revoke execute on function o{k}() from public"]
    if kind == "view":
        return [f"create or replace view o{k} as select '{value}'::text as a",
                f"comment on view o{k} is '{stamp}'", f"grant select on o{k} to crash_reader"]
    made = (f"create table o{k} partition of base(id primary key, a default '{value}') {span(k)}" if kind == "partition"
            else f"create table o{k}(id int primary key, a text default '{value}')")
    return [made, f"insert into {'base' if kind == 'partition' else f'o{k}'} values({k * 10 + 1},'1')",
            f"create trigger t before update on o{k} for each row execute function public.crash_keep()",
            f"grant select on o{k} to crash_reader", f"comment on table o{k} is '{stamp}'"]


def change(state, stamp, rng):
    """The statements of one transaction, and the state that it leaves."""
    new, sql = dict(state), []
    for k in rng.sample(range(OBJECTS), rng.randint(1, 3)):
        old = new.pop(k, None)
        if old and rng.random() < .25:
            sql.append(drop(k, old))
            continue
        if old and old[0] in ("table", "partition") and rng.random() < .5:
            text, new[k] = turn(k, old)
            sql.append(text)
            continue
        made = (rng.choice(["function", "view", "table", "partition"]), stamp, rng.choice(SIZES))
        if old and (old[0] != made[0] or made[0] in ("table", "partition")):
            sql.append(drop(k, old))
        sql += create(k, made)
        new[k] = made
    return sql, new


def refreshed(sql, rng):
    """`sql` with a REFRESH at the end if it changed what the table `base` holds."""
    if any("partition" in s or s.startswith(("drop table", "insert into base")) for s in sql):
        return sql + [f"refresh materialized view {rng.choice(['', 'concurrently'])} seen"]
    return sql


def ran(c, sql):
    """Whether the statement went on in its transaction. Of two transactions
    that made objects and then need the serialized path, one is a deadlock."""
    result = c.query(sql)
    failed = [r.error for r in result if r.error]
    assert all(e["C"] in ("40P01", "25P02") for e in failed), (sql[:180], failed)
    assert result.status == ("E" if failed else "T"), (sql[:180], result.status)
    return not failed


def session(n, state, stamps, seed):
    """Change the schema until the server is gone. Returns the states that are allowed."""
    rng, done = random.Random(seed), 0
    allowed = [state]
    try:
        with connect() as c:
            query(c, f"set search_path = s{n}")
            while True:
                stamps[n] += 1
                sql, new = change(allowed[0], stamps[n], rng)
                sql = refreshed(sql, rng)
                if len(sql) == 1 and rng.random() < .5:
                    allowed.append(new)
                    query(c, sql[0])
                else:
                    query(c, "begin", "T")
                    if not all([ran(c, one) for one in sql]) or rng.random() < .2:
                        query(c, "rollback")
                        continue
                    allowed.append(new)
                    query(c, "commit")
                allowed = [new]
                done += 1
    except LOST:
        return allowed, done


def indexer(there):
    """Make and drop indexes beside writers until the server is gone. Returns the names that may be there."""
    allowed = [there]
    try:
        with connect() as c:
            query(c, "set search_path = busy")
            while True:
                if allowed[0]:
                    allowed.append(set())
                    query(c, f"drop index concurrently {min(allowed[0])}")
                    allowed = [set()]
                name = random.choice(["i_v", "i_u"])
                allowed.append({name})
                query(c, f"create {'unique ' if name == 'i_u' else ''}index concurrently {name} on t({'u' if name == 'i_u' else 'v, id'})")
                allowed = [{name}]
    except LOST:
        return allowed


def writer(n):
    """Change rows of the indexed table until the server is gone. Returns how often."""
    rng, done = random.Random(), 0
    try:
        with connect() as c:
            query(c, "set search_path = busy")
            while True:
                k = rng.randrange(ROWS) // 2 * 2 + n
                query(c, rng.choice([f"update t set v = v + 1, u = -u where id = {k}", f"delete from t where id = {k}",
                                     f"insert into t values({k}, {k % 97}, {k + 1}) on conflict (id) do update set v = 0"]))
                done += 1
    except LOST:
        return done


def indexes(c):
    """The indexes that are there, after comparing each with its table."""
    query(c, "set search_path = busy")
    names = query(c, "select c.relname, i.indisvalid from pg_index i join pg_class c on c.oid = i.indexrelid"
                     " where i.indrelid = 'busy.t'::regclass and not i.indisprimary").rows
    assert all(valid == "t" for _, valid in names), names
    for name, _ in names:
        ask = "select v, id from t where v >= 0 order by v, id" if name == "i_v" else "select u, id from t where u > -1000000 order by u"
        seen = []
        for scan in ("on", "off"):
            query(c, f"set enable_seqscan={scan}; set enable_indexscan={'off' if scan == 'on' else 'on'}; "
                     f"set enable_indexonlyscan={'off' if scan == 'on' else 'on'}")
            seen.append(query(c, ask).rows)
        plan = query(c, "explain " + ask).rows
        assert any(name in row[0] for row in plan), (name, plan)
        assert seen[0] == seen[1], (name, len(seen[0]), len(seen[1]))
        query(c, "reset enable_seqscan; reset enable_indexscan; reset enable_indexonlyscan")
    return {name for name, _ in names}


def found(c, n):
    """What the schema holds, with each value read through its object."""
    query(c, f"set search_path = s{n}")
    names = query(c, f"""select relname, case when relkind = 'v' then 'view' when relispartition then 'partition'
                                  else 'table' end from pg_class
                         where relnamespace = 's{n}'::regnamespace and relkind in ('r','v')
                         union all select proname, 'function' from pg_proc where pronamespace = 's{n}'::regnamespace""").rows
    state = {}
    for name, kind in names:
        # A row can't hold the largest defaults, so a table's is read from the catalog.
        value = query(c, {"function": f"select {name}()", "view": f"select a from {name}",
                          }.get(kind, f"select split_part(pg_get_expr(adbin, adrelid), chr(39), 2) from pg_attrdef"
                                   f" where adrelid = '{name}'::regclass")).rows
        assert len(value) == 1, (n, name, kind, len(value))
        stamp, rest = value[0][0].split(":")
        assert rest == "x" * len(rest), (n, name, kind)
        if kind in ("table", "partition"):
            into = "base" if kind == "partition" else name
            query(c, f"begin; insert into {into} values({int(name[1:]) * 10 + 2},'1')", "T")
            assert query(c, f"select count(distinct a) from {name}", "T").rows == [["1"]], (n, name)
            query(c, "rollback")
        object = f"'{name}()'::regprocedure, 'pg_proc'" if kind == "function" else f"'{name}'::regclass, 'pg_class'"
        note = query(c, f"select obj_description({object})").rows
        assert note == [[stamp]], (n, name, note, stamp)
        allowed = (f"has_function_privilege('crash_reader','{name}()','execute')" if kind == "function"
                   else f"has_table_privilege('crash_reader','{name}','select')")
        assert query(c, "select " + allowed).rows == [["f" if kind == "function" else "t"]], (n, name)
        if kind in ("table", "partition"):
            assert query(c, f"select count(*) from pg_trigger where tgrelid = '{name}'::regclass").rows == [["1"]], (n, name)
        k = int(name[1:])
        assert k not in state, (n, name)
        state[k] = (kind, int(stamp), len(rest))
    # Each partition holds its row, and nothing else is in the table.
    rows = query(c, "select tableoid::regclass::text, id from base order by id").rows
    assert rows == [[f"o{k}", str(k * 10 + 1)] for k in sorted(state) if state[k][0] == "partition"], (n, rows, state)
    for scan in ("on", "off"):
        query(c, f"set enable_seqscan={scan}")
        got = query(c, "select id from seen where id>=0 order by id").rows
        assert got == [[id] for _, id in rows], (n, scan, got, rows)
    query(c, "reset enable_seqscan")
    return state


def run(root, rounds):
    states, stamps = [{} for _ in range(CLIENTS)], [0] * CLIENTS
    seed = int(os.environ.get("RATTLEDB_SEED", random.randrange(1 << 30)))
    print("seed", seed, flush=True)
    rng = random.Random(seed)
    total = unanswered = kept = 0
    with server(root), connect() as c:
        query(c, "create role crash_reader")
        query(c, "create function public.crash_keep() returns trigger language plpgsql as $$begin return new; end$$")
        for n in range(CLIENTS):
            query(c, f"create schema s{n}; create table s{n}.base(id int not null, a text) partition by range(id); "
                     f"create materialized view s{n}.seen as select id from s{n}.base; create unique index on s{n}.seen(id)")
        query(c, f"create schema busy; create table busy.t(id int primary key, v int, u int); "
                 f"insert into busy.t select g, g % 97, g + 1 from generate_series(0, {ROWS} - 1) g")
    made, changes = set(), 0
    with ThreadPoolExecutor(CLIENTS + 3) as pool:
        for _ in range(rounds):
            with server(root) as proc:
                work = [pool.submit(session, n, states[n], stamps, rng.random()) for n in range(CLIENTS)]
                making = pool.submit(indexer, made)
                writers = [pool.submit(writer, n) for n in range(2)]
                time.sleep(rng.uniform(.1, 1.2))
                early = [w for w in [*work, making, *writers] if w.done()]
                proc.send_signal(signal.SIGKILL)
                proc.wait()
                results = [w.result() for w in work]
                assert not early, ("a session ended before the kill", [w.exception() for w in early])
                changes += sum(w.result() for w in writers)
            with server(root), connect() as c:
                before, made = making.result(), indexes(c)
                assert made in before, (made, before)
                for n, (allowed, done) in enumerate(results):
                    total += done
                    now = found(c, n)
                    assert now in allowed, (n, now, allowed)
                    if len(allowed) == 2:
                        unanswered += 1
                        kept += now == allowed[1]
                    states[n] = now
    print(f"{rounds} kills, {total} schema transactions, {unanswered} commits without an answer, {kept} of them kept, {changes} changes of an indexed table")
    assert total > rounds


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(dir=os.environ["TEST_TMPDIR"], prefix="rattledb-port-") as tmp:
        run(Path(tmp), int(sys.argv[1]) if len(sys.argv) > 1 else 20)
