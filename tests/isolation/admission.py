"""rattleDB-only scheduling assertions on a disposable snapshot-enabled node."""
from contextlib import ExitStack
from pathlib import Path
import select
import socket
import struct
import sys
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "e2e"))
import pgclient
from protocol import parse, simple, sync, transcript


def send(c, sql):
    c._send(*simple(sql))


def drain(c):
    result = []
    while True:
        kind, data = c._read_message()
        if kind == "Z":
            return result
        if kind == "C":
            result.append(data.cstring())
        if kind == "E":
            result.append(pgclient._fields(data)["C"])


def blocked(c):
    assert not select.select([c.sock], [], [], .08)[0], "expected queued command"


def ok(c, sql):
    result = c.query(sql)
    for row in result:
        assert not row.error, (sql, row.error)
    return result[-1].rows


def rows_or_code(c, sql):
    """Rows of the last result, or the SQLSTATE of the first error."""
    for r in c.query(sql):
        if r.error:
            return r.error["C"]
    return r.rows


def ready(c, seconds):
    return bool(select.select([c.sock], [], [], seconds)[0])


def schema_pin(connect):
    """DDL from a routine or trigger publishes a new generation without
    the top-level barrier. An RR reader must keep the definitions of its
    cut, or fail cleanly; never wrong rows or XX001. PostgreSQL would
    block the DDL on locks instead, so these are rattleDB-only."""
    w, a = connect(), connect()
    ok(w, "create table pin_t(i int); insert into pin_t values (1),(2)")
    ok(w, "create function pin_add() returns int language plpgsql as "
          "$$ begin alter table pin_t add column j int default 7; return 1; end $$")
    ok(w, "create table pin_d(i int); insert into pin_d values (1),(2)")
    ok(w, "create function pin_swap() returns int language plpgsql as "
          "$$ begin drop table pin_d; create table pin_d(x text); insert into pin_d values ('a'); return 1; end $$")
    ok(w, "create table pin_k(i int); insert into pin_k values (1),(2); create table pin_u(i int)")
    ok(w, "create function pin_tf() returns trigger language plpgsql as "
          "$$ begin alter table pin_k add column k int default 5; return new; end $$")
    ok(w, "create trigger pin_tr after insert on pin_u for each row execute function pin_tf()")
    cases = [
        ("pin_t", "select pin_add()", "SELECT 1", [["1"], ["2"]], [["1", "7"], ["2", "7"]]),
        ("pin_d", "select pin_swap()", "SELECT 1", [["1"], ["2"]], [["a"]]),
        ("pin_k", "insert into pin_u values (1)", "INSERT 0 1", [["1"], ["2"]], [["1", "5"], ["2", "5"]]),
    ]
    for table, ddl, tag, old, new in cases:
        read = "select * from %s order by 1" % table
        ok(a, "begin isolation level repeatable read")
        assert ok(a, read) == old
        # The routine's DDL does not wait for the reader: this is the path
        # that bypasses the barrier.
        send(w, ddl)
        assert ready(w, 5), table
        assert drain(w) == [tag], table
        seen = rows_or_code(a, read)
        assert seen in (old, "40001"), (table, seen)
        ok(a, "rollback")
        assert ok(a, read) == new, table
        # READ COMMITTED takes definitions and image together per statement.
        ok(a, "begin")
        assert ok(a, read) == new
        ok(a, "rollback")
    ok(w, "drop table pin_t, pin_d, pin_k, pin_u")
    ok(w, "drop function pin_add(); drop function pin_swap(); drop function pin_tf()")


def barrier_retry(connect):
    """A cancelled barrier wait recovered with ROLLBACK TO must wait again."""
    w, a = connect(), connect()
    ok(w, "create table bar_t(i int); insert into bar_t values (1)")
    ok(a, "begin isolation level repeatable read")
    assert ok(a, "select i from bar_t") == [["1"]]
    ok(w, "set statement_timeout='200ms'")
    ok(w, "begin; savepoint s")
    send(w, "alter table bar_t add n int")
    assert drain(w) == ["57014"]
    ok(w, "rollback to s")
    ok(w, "set statement_timeout=0")
    send(w, "alter table bar_t add n int")
    blocked(w)
    assert ok(a, "select * from bar_t") == [["1"]]
    ok(a, "commit")
    assert drain(w) == ["ALTER TABLE"]
    ok(w, "commit")
    assert ok(a, "select * from bar_t") == [["1", None]]
    ok(w, "drop table bar_t")


def names_like_statements(connect):
    """A column may be called `comment` or `call`. Reading or writing one
    leaves the installer to others, as with any other name."""
    a, b = connect(), connect()
    ok(a, "create table named_t(i int, comment text, call int); insert into named_t values (1, 'x', 1), (2, 'y', 2); "
          "create view named_v as select i as execute, comment from named_t")
    for c in (a, b):
        ok(c, "begin isolation level serializable")
        assert ok(c, "select i as copy, comment from named_t order by 1") == [["1", "x"], ["2", "y"]]
        assert ok(c, "select count(*) from named_v") == [["2"]]
    ok(a, "insert into named_t(i, comment) values (3, 'z')")
    # Under the installer lease this one would wait for the other COMMIT.
    send(b, "update named_t set comment = 'w', call = 3 where i = 1")
    assert ready(b, 5) and drain(b) == ["UPDATE 1"]
    ok(a, "commit")
    # Each read what the other wrote.
    assert rows_or_code(b, "commit") == "40001"
    ok(a, "drop table named_t cascade")


def ddl_beside_readers(connect):
    """An open transaction that created something lets readers go on, and
    can still take the stronger lock while a writer queues behind it."""
    w, a = connect(), connect()
    ok(w, "create table ddl_t(i int primary key); insert into ddl_t values (1)")
    ok(w, "begin; create table ddl_new(i int); insert into ddl_new values (1); create index ddl_i on ddl_t(i); "
          "create view ddl_v as select i from ddl_t; comment on table ddl_t is 'x'")
    assert ok(a, "select i from ddl_t") == [["1"]]
    assert rows_or_code(a, "select i from ddl_new") == "42P01"
    ok(a, "begin")
    assert ok(a, "select count(*) from pg_class where relname like 'ddl~_%' escape '~'") == [["2"]]
    send(a, "update ddl_t set i = 2")
    blocked(a)
    ok(w, "alter table ddl_t add n int; drop table ddl_new; commit")
    assert drain(a) == ["UPDATE 1"]
    assert ok(a, "select * from ddl_v") == [["2"]]
    ok(a, "commit")
    # New tables are private until COMMIT: neither creator waits for the other.
    ok(w, "begin")
    ok(a, "begin")
    assert ok(w, "select i from ddl_t") == ok(a, "select i from ddl_t") == [["2"]]
    ok(w, "create table ddl_1(i int)")
    ok(a, "create table ddl_2(i int); commit")
    ok(w, "drop view ddl_v; commit")
    # A new table beside a transaction that keeps its snapshot doesn't keep it from writing.
    ok(a, "begin isolation level repeatable read")
    assert ok(a, "select i from ddl_t") == [["2"]]
    ok(w, "create table ddl_3(i int)")
    ok(a, "update ddl_t set i = 3; commit")
    ok(a, "begin isolation level repeatable read read only")
    assert ok(a, "select i from ddl_t") == [["3"]]
    ok(w, "create table ddl_4(i int)")
    assert ok(a, "select i from ddl_t") == [["3"]]
    ok(a, "commit")
    ok(w, "drop table ddl_t, ddl_1, ddl_2, ddl_3, ddl_4")


def ddl_waits_apart(connect):
    """A schema change that waits for a writer must not hold up the change
    that the writer goes on to make."""
    with connect() as a, connect() as b:
        ok(a, "create table apart(i int)")
        for first in ["insert into apart values (1)", "create table apart_new(i int)"]:
            for alone, tag in [("truncate apart_old restart identity", "TRUNCATE TABLE"),
                               ("alter table apart_old set unlogged", "ALTER TABLE")]:
                ok(a, "create table if not exists apart_old(i int)")
                ok(a, "begin; " + first)
                send(b, alone)
                blocked(b)
                ok(a, "create or replace function apart_g() returns int language sql as 'select 2'; commit")
                assert drain(b) == [tag]
                ok(a, "drop table if exists apart_new")
            # One that a lock on its table is enough for doesn't wait at all.
            ok(a, "begin; " + first)
            ok(b, "truncate apart_old; drop table apart_old")
            ok(a, "commit; drop table if exists apart_new")
        # Two indexes of one table are made one after the other; PostgreSQL makes them side by side.
        ok(a, "begin; create index apart_1 on apart(i)")
        send(b, "create index apart_2 on apart(i)")
        blocked(b)
        ok(a, "commit")
        assert drain(b) == ["CREATE INDEX"]
        # A change on a kept snapshot holds up everybody.
        ok(a, "begin isolation level repeatable read; alter table apart add column j int")
        send(b, "select 1 from apart_g()")
        blocked(b)
        ok(a, "commit")
        assert drain(b) == ["SELECT 1"]
        ok(a, "drop table if exists apart, apart_old; drop function apart_g()")


def partitions_apart(connect):
    """What a changed set of partitions does to statements that met it, where
    PostgreSQL does something else."""
    attach = "alter table parted attach partition parted_2 for values from (10) to (20)"
    fresh = ("create table parted(k int primary key, v int) partition by range(k); "
             "create table parted_1 partition of parted for values from (0) to (10); "
             "create table parted_rest partition of parted default; insert into parted values(1,1),(50,1); "
             "create table parted_2(k int primary key, v int); insert into parted_2 values(12,1)")
    with connect() as a, connect() as b:
        ok(a, fresh)
        # A row for the default partition that waited goes to the new one
        # where it belongs now. PostgreSQL raises 23514.
        ok(a, "begin; " + attach)
        send(b, "insert into parted values(15,1)")
        blocked(b)
        ok(a, "commit")
        assert drain(b) == ["INSERT 0 1"]
        assert ok(a, "select tableoid::regclass, k from parted order by k") == [
            ["parted_1", "1"], ["parted_2", "12"], ["parted_2", "15"], ["parted_rest", "50"]]
        # An UPDATE that knows the old partitions only starts over, too.
        ok(a, "alter table parted detach partition parted_2; begin; " + attach)
        send(b, "update parted set v=v+1")
        blocked(b)
        ok(a, "commit")
        assert drain(b) == ["UPDATE 4"]
        # The constant leaves one partition to lock.
        ok(a, "begin; lock table parted_2")
        ok(b, "update parted set v=v+1 where k=1; delete from parted where k=1")
        ok(a, "commit; alter table parted detach partition parted_2")
        # A kept snapshot goes on reading the partitions that it has, but may
        # not write with them. PostgreSQL's sees the new one without its rows.
        ok(a, "create table if not exists parted_other(i int)")
        ok(b, "begin isolation level repeatable read; select * from parted_other")
        ok(a, attach)
        assert ok(b, "select k from parted") == [["50"]]
        assert rows_or_code(b, "insert into parted values(16,1)") == "40001"
        ok(b, "rollback")
        assert ok(b, "select k from parted order by k") == [["12"], ["15"], ["50"]]
        ok(a, "drop table parted, parted_other")


def refreshed_late(connect):
    """A REFRESH that waited for another one has the rows that were committed
    by then. PostgreSQL's still reads what it saw when it began to wait, and
    so takes the first one's rows out again."""
    with connect() as a, connect() as b, connect() as c:
        ok(a, "create table refreshing(k int, v int); insert into refreshing values(1,1); create table refreshing_not(i int); "
              "create materialized view refreshed as select * from refreshing; create unique index on refreshed(k)")
        for k, first, second in ((2, "", ""), (3, "", "concurrently"), (4, "concurrently", ""), (5, "concurrently", "concurrently")):
            ok(a, f"begin; insert into refreshing values({k},1); refresh materialized view {first} refreshed")
            send(b, f"refresh materialized view {second} refreshed")
            blocked(b)
            ok(c, "insert into refreshing_not values(1)")
            ok(a, "commit")
            assert drain(b) == ["REFRESH MATERIALIZED VIEW"]
            assert ok(c, "select max(k), count(*) from refreshed") == [[str(k), str(k)]]
        # A kept snapshot reads on what it had, which PostgreSQL's doesn't
        # after a REFRESH without CONCURRENTLY.
        ok(b, "begin isolation level repeatable read; select count(*) from refreshing_not")
        ok(a, "insert into refreshing values(6,1); refresh materialized view refreshed")
        assert ok(b, "select max(k) from refreshed") == [["5"]]
        ok(b, "commit")
        assert ok(b, "select max(k) from refreshed") == [["6"]]
        # Rows that stay the same are not written: they keep their places.
        places = ok(a, "select ctid, xmin, k from refreshed order by k")
        ok(a, "update refreshing set v=2 where k=3; refresh materialized view concurrently refreshed")
        now = ok(a, "select ctid, xmin, k from refreshed order by k")
        assert [x == y for x, y in zip(places, now)] == [True, True, False, True, True, True], (places, now)
        ok(a, "drop table refreshing, refreshing_not cascade")


def called_per_row(connect):
    """A query that calls a writing function for each row holds nobody up,
    and has one view, while each call of the function reads the newest one."""
    with connect() as a, connect() as b, connect() as c, connect() as d:
        ok(a, "create table calling(k int primary key, v int); insert into calling select g, 10 from generate_series(1,400) g; "
              "create table called(n int primary key, who int); "
              "create function next_call(who int) returns int language plpgsql as $$ declare n int; begin perform pg_advisory_xact_lock(4711); "
              "select coalesce(max(x.n),0)+1 into n from called x; insert into called values(n,who); return n; end $$; "
              "create function note_call(k int) returns int language plpgsql as $$ begin insert into called values(-k,0); return (select sum(v) from calling); end $$")
        # Everybody else commits while the transaction is open.
        ok(a, "begin; select count(next_call(0)) from calling")
        ok(b, "update calling set v=v where k=1; insert into calling values(1000,0); delete from calling where k=1000")
        # Two others want the function's lock. The numbers have no gap, and none is there twice.
        send(c, "select count(next_call(1)) from calling where k<=100")
        send(d, "insert into calling select 2000+next_call(2), 0 from calling where k<=100")
        blocked(c)
        blocked(d)
        ok(a, "commit")
        assert drain(c) == ["SELECT 1"] and drain(d) == ["INSERT 0 100"]
        assert ok(a, "select count(*), min(n), max(n) from called") == [["600", "1", "600"]]
        ok(a, "delete from calling where k>2000")
        # Money that moves meanwhile is always there once, for the query as for the function.
        send(c, "select 1/(count(distinct s)=1 and min(s)=4000 and min(f)=4000 and max(f)=4000)::int from (select (select sum(v) from calling x where x.k<>-t.k) as s, note_call(k) as f from calling t) q")
        for k in range(1, 200): ok(b, f"update calling set v=v+case k when {k} then -1 else 1 end where k in ({k},{k + 200})")
        assert drain(c) == ["SELECT 1"]
        assert ok(a, "select sum(v), (select count(*) from called where n<0) from calling") == [["4000", "400"]]
        # The function comes across something that needs the installer: the statement runs again there, once.
        ok(a, "create function made_call(k int) returns int language plpgsql as $$ begin insert into called values(k+5000,0); "
              "execute 'create table if not exists calling_new(i int)'; return k; end $$")
        assert ok(a, "select count(made_call(k)) from calling") == [["400"]]
        assert ok(a, "select count(*) from called where n>5000") == [["400"]]
        ok(a, "drop table calling, called, calling_new; drop function next_call(int), note_call(int), made_call(int)")


def batch_texts(connect):
    """A BEGIN ATOMIC body splits differently from the parser; the batch
    then runs through the installer instead of misclassifying."""
    w, a = connect(), connect()
    ok(w, "create table atom_t(i int); insert into atom_t values (1)")
    ok(w, "begin; update atom_t set i = 2")
    send(a, "create function atom_f() returns int language sql begin atomic select 1; end; select i from atom_t")
    blocked(a)
    ok(w, "commit")
    assert drain(a) == ["CREATE FUNCTION", "SELECT 1"]
    ok(w, "drop function atom_f(); drop table atom_t")


def join_locks(connect):
    """Locking joins use index paths and probes instead of a cross
    product, and lock only the rows they return. Bounds are loose:
    a cross product of 3,000 x 3,000 rows takes many seconds."""
    w, a = connect(), connect()
    ok(w, "create table lj1(id int primary key, v int); create table lj2(id int primary key, w int); "
          "insert into lj1 select g, g from generate_series(1,3000) g; "
          "insert into lj2 select g, g from generate_series(1,3000) g")
    cases = [
        ("select lj1.id from lj1 join lj2 on lj1.id=lj2.id where lj1.id=7 for update of lj1", [["7"]], .5),
        ("select lj1.id from lj1, lj2 where lj1.id=lj2.id and lj1.id between 10 and 12 for update",
         [["10"], ["11"], ["12"]], .5),
        ("select lj1.id from lj1 join lj2 on lj2.id=lj1.v for update of lj1", 3000, 3),
    ]
    for sql, rows, bound in cases:
        ok(w, "begin")
        start = time.monotonic()
        result = rows_or_code(w, sql)
        elapsed = time.monotonic() - start
        ok(w, "rollback")
        if isinstance(rows, int):
            assert isinstance(result, list) and len(result) == rows, (sql, result)
        else:
            assert result == rows, (sql, result)
        assert elapsed < bound, (sql, elapsed)
    # Only returned rows are locked: other rows stay free.
    ok(w, "begin")
    assert ok(w, "select lj1.id from lj1 join lj2 on lj1.id=lj2.id where lj1.id=7 for update") == [["7"]]
    assert ok(a, "select id from lj1 where id=8 for update nowait") == [["8"]]
    assert ok(a, "select id from lj2 where id=8 for update nowait") == [["8"]]
    assert rows_or_code(a, "select id from lj2 where id=7 for update nowait") == "55P03"
    ok(w, "rollback")
    ok(w, "drop table lj1, lj2")


def reindex_beside_index(connect):
    """REINDEX waits with nothing in hand for a transaction that made an index,
    which can go on to write; and of two REINDEX of a table one waits for the other.
    PostgreSQL's REINDEX goes past the first, so this is rattleDB-only."""
    w, a, b, r = connect(), connect(), connect(), connect()
    ok(w, "create table re_t(i int primary key, v int); insert into re_t select i, i from generate_series(1, 50) i")
    for change in ("insert into re_t values (100, 1)", "delete from re_t where i = 7", "alter table re_t alter v type bigint",
                   "copy re_t from program", "truncate re_t"):
        ok(w, "begin; create index re_v on re_t(v)")
        send(a, "reindex table re_t")
        send(b, "reindex index re_t_pkey")
        blocked(a)
        blocked(b)
        # Longer than deadlock_timeout, had each had a part of what the other needs.
        ok(w, "set local deadlock_timeout = '20ms'")
        if change.startswith("copy"):
            w._send(b"Q", b"copy re_t from stdin\0")
            assert w._read_message()[0] == "G"
            w._send(b"d", b"200\t1\n")
            w._send(b"c", b"")
            assert drain(w) == ["COPY 1"]
        else:
            ok(w, change)
        if change.startswith(("insert", "copy", "delete")):
            # Readers go on beside the two that wait.
            assert ok(r, "select count(*) from re_t where i > 0") == [["50"]]
        ok(w, "rollback")
        assert drain(a) == ["REINDEX"]
        assert drain(b) == ["REINDEX"]
    # Both wait for a writer, and then one for the other.
    ok(w, "begin; insert into re_t values (100, 1)")
    send(a, "reindex table re_t")
    send(b, "reindex table re_t")
    blocked(a)
    blocked(b)
    ok(w, "commit")
    assert (drain(a), drain(b)) == (["REINDEX"], ["REINDEX"])
    assert ok(w, "select count(*) from re_t where i > 0") == [["51"]]
    ok(w, "drop table re_t")


def jobs(addr):
    from concurrent.futures import ThreadPoolExecutor
    from threading import Barrier

    start = Barrier(8, timeout=10)

    def worker(_):
        with pgclient.connect(*addr, timeout=10) as c:
            start.wait()
            taken = []
            while True:
                result = ok(c, "begin; select k from iso_jobs order by k limit 1 for update skip locked")
                if not result:
                    ok(c, "rollback")
                    return taken
                key = int(result[0][0])
                assert ok(c, f"delete from iso_jobs where k={key} returning k") == result
                ok(c, "commit")
                taken.append(key)

    with pgclient.connect(*addr, timeout=10) as admin:
        ok(admin, "create table iso_jobs(k int primary key); "
                  "insert into iso_jobs select g from generate_series(1,1000) g")
        with ThreadPoolExecutor(8) as pool:
            batches = list(pool.map(worker, range(8)))
        assert all(batches) and sorted(k for group in batches for k in group) == list(range(1,1001))
        assert not ok(admin, "select k from iso_jobs")
        ok(admin, "drop table iso_jobs")
        print("8 workers drained 1000 distinct jobs", list(map(len,batches)))


def main(port):
    addr = ("127.0.0.1", port)
    with ExitStack() as stack:
        def connect():
            return stack.enter_context(pgclient.connect(*addr, timeout=4))
        w, a, b, d, x, y = [connect() for _ in range(6)]
        ok(w, "create table fifo(i int primary key); insert into fifo values(1)")
        ok(d, "set statement_timeout='100ms'")
        ok(w, "begin; update fifo set i=2")
        assert list(transcript(a, [parse("select i from fifo"), sync])) == ["1", "Z 49"]
        for c in (a, b, x, y):
            send(c, "begin; update fifo set i=i+1")
            blocked(c)
        assert ok(d, "select count(*) from pg_locks where not granted") == [["4"]]
        assert ok(d, "select count(*) from pg_stat_activity where wait_event_type='Lock'") == [["4"]]
        send(d, "delete from fifo")
        assert drain(d) == ["57014"]
        with socket.create_connection(addr, timeout=3) as sock:
            sock.sendall(struct.pack("!IIII", 16, 80877102, b.backend_pid, b.backend_key))
            assert sock.recv(1) == b""
        assert drain(b) == ["BEGIN", "57014"]
        x.sock.close()
        ok(w, "commit")
        assert drain(a) == ["BEGIN", "UPDATE 1"]
        blocked(y)
        ok(a, "commit")
        assert drain(y) == ["BEGIN", "UPDATE 1"]
        ok(y, "commit")
        assert ok(w, "select i from fifo") == [["4"]]
        ok(a, "begin isolation level repeatable read; select i from fifo")
        send(w, "alter table fifo add n int")
        blocked(w)
        ok(a, "rollback")
        assert drain(w) == ["ALTER TABLE"]
        ok(a, "begin isolation level serializable; select i from fifo")
        send(w, "delete from fifo")
        assert drain(w) == ["DELETE 1"]
        ok(a, "commit")
        # After a savepoint rollback following 40001, SSI stays poisoned until ROLLBACK.
        ok(b, "rollback")
        ok(w, "create table ssi_a(k int primary key, v int); create table ssi_b(k int primary key, v int)")
        ok(w, "insert into ssi_a values (1,10); insert into ssi_b values (1,20)")
        ok(a, "begin isolation level serializable; select v from ssi_b where k=1")
        ok(b, "begin isolation level serializable; select v from ssi_b where k=1; update ssi_a set v=11 where k=1; commit")
        ok(a, "select v from ssi_a where k=1; savepoint sp")
        send(a, "update ssi_b set v=21 where k=1")
        assert drain(a) == ["40001"]
        ok(a, "rollback to savepoint sp")
        send(a, "select v from ssi_a where k=1")
        assert drain(a) == ["40001"]
        ok(a, "rollback")
        # Serialized fallback paths (writable view, PL/pgSQL, trigger, mid-txn switch)
        # must record physical-store SIReadLocks so write skew still raises 40001.
        ok(w, "create view ssi_va as select k, v from ssi_a")
        ok(w, "create function ssi_fn() returns int language plpgsql as $$ declare x int; begin select v into x from ssi_b where k=1; update ssi_a set v = x + 1 where k=1; return x; end; $$")
        ok(w, "update ssi_a set v=10 where k=1; update ssi_b set v=20 where k=1")
        ok(a, "begin isolation level serializable; select v from ssi_a where k=1")
        ok(b, "begin isolation level serializable; update ssi_va set v=(select v from ssi_b where k=1)+1 where k=1; commit")
        send(a, "update ssi_b set v=21 where k=1")
        assert drain(a) == ["40001"]
        ok(a, "rollback")
        ok(w, "update ssi_a set v=10 where k=1; update ssi_b set v=20 where k=1")
        ok(a, "begin isolation level serializable; select v from ssi_a where k=1")
        ok(b, "begin isolation level serializable; select ssi_fn(); commit")
        send(a, "update ssi_b set v=21 where k=1")
        assert drain(a) == ["40001"]
        ok(a, "rollback")
        ok(w, "update ssi_a set v=10 where k=1; update ssi_b set v=20 where k=1")
        ok(a, "begin isolation level serializable; select v from ssi_a where k=1")
        ok(b, "begin isolation level serializable; select 1; update ssi_va set v=11 where k=1; select v from ssi_b where k=1; commit")
        send(a, "update ssi_b set v=21 where k=1")
        assert drain(a) == ["40001"]
        ok(a, "rollback")
        ok(w, "create function ssi_trig() returns trigger language plpgsql as $$ declare x int; begin select v into x from ssi_b where k=1; new.v := x + 1; return new; end; $$")
        ok(w, "create trigger t_ssi_a before update on ssi_a for each row execute function ssi_trig()")
        ok(w, "update ssi_a set v=10 where k=1; update ssi_b set v=20 where k=1")
        ok(a, "begin isolation level serializable; select v from ssi_a where k=1")
        ok(b, "begin isolation level serializable; update ssi_a set v=0 where k=1; commit")
        send(a, "update ssi_b set v=21 where k=1")
        assert drain(a) == ["40001"]
        ok(a, "rollback")
        # Disjoint private DELETEs on the same table resolve base RowIds and commit together.
        ok(w, "create table ssi_del(k int primary key, v int); insert into ssi_del values (1,10),(2,20),(3,30),(4,40)")
        ok(a, "begin isolation level serializable; select v from ssi_del where k=1; delete from ssi_del where k=2")
        ok(b, "begin isolation level serializable; select v from ssi_del where k=3; delete from ssi_del where k=4")
        ok(a, "commit")
        ok(b, "commit")
        assert ok(w, "select k from ssi_del order by k") == [["1"], ["3"]]
        ok(w, "drop table ssi_del; drop trigger t_ssi_a on ssi_a; drop function ssi_trig(); drop function ssi_fn(); drop view ssi_va; drop table ssi_a; drop table ssi_b")
        ok(w, "drop table fifo")
        schema_pin(connect)
        barrier_retry(connect)
        names_like_statements(connect)
        ddl_beside_readers(connect)
        ddl_waits_apart(connect)
        partitions_apart(connect)
        refreshed_late(connect)
        called_per_row(connect)
        batch_texts(connect)
        join_locks(connect)
        reindex_beside_index(connect)
        jobs(addr)
        print("FIFO, cancel, timeout, disconnect, ParseComplete, DDL barrier, serializable, "
              "routine/trigger DDL pins, barrier retry, names like statements, DDL apart, partitions apart, batch texts, join locks, REINDEX beside CREATE INDEX passed")


if __name__ == "__main__":
    main(int(sys.argv[1]))
