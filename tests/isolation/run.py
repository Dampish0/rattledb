"""Replay named, ordered cross-session steps. Record only on PostgreSQL 17.

Use a disposable cluster, or with --database a database of your own. A step that would wait for a future client
packet fails by socket timeout. Portal steps retain exact DataRow frames.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
import time
from contextlib import ExitStack
import json
from pathlib import Path
import sys

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent / "e2e"))
import pgclient
from protocol import parse, bind, execute, portal, sync, together, transcript

PAIR = "select k,v from iso_pair order by k"
TOTAL = "select sum(v) from iso_pair"
RR = "begin isolation level repeatable read"
SETUP = """
create table iso_pair(k int primary key, v int, payload text);
create index iso_value on iso_pair(v);
create sequence iso_counter;
create table iso_child(k int references iso_pair(k));
create table iso_defer(k int references iso_pair(k) deferrable initially deferred);
create function iso_move() returns integer language plpgsql as $$
begin update iso_pair set v=v-10 where k=1; return 30; end $$;
create function iso_total() returns bigint language sql stable as 'select sum(v) from iso_pair';
create role iso_reader;
grant select on iso_pair to iso_reader;
alter table iso_pair enable row level security;
create policy iso_positive on iso_pair using (v > 0);
create policy iso_even on iso_pair as restrictive using (k < 10);
create sequence iso_seq;
create table iso_serial(id serial primary key, v int);
create table iso_ident(id int generated always as identity primary key, v int);
create extension if not exists btree_gist;
create table iso_room(room int, during int4range, exclude using gist (room with =, during with &&));
create table iso_hash(k int, exclude using hash (k with =));
create table iso_late(r int4range, exclude using gist (r with &&) deferrable initially deferred);
create table iso_a(k int primary key, v int);
create table iso_b(k int primary key, v int);
create table iso_c(k int primary key, v int);
create view iso_view as select k, v as amount from iso_a where v < 100;
create table iso_part(k int primary key, v int) partition by range (k);
create table iso_part1 partition of iso_part for values from (0) to (10);
create table iso_part2 partition of iso_part for values from (10) to (20);
create view iso_over as select k, v from iso_part where v < 100;
create table iso_trig(k int primary key, v int);
create function iso_bump() returns trigger language plpgsql as $$ begin new.v := new.v + 1; return new; end $$;
create trigger iso_bump before update on iso_trig for each row execute function iso_bump();
create table iso_log(k int, op text, by text, calm int, v int);
create table iso_fire(k int primary key, v int);
create function iso_calm() returns int language plpgsql stable as $$
begin perform pg_advisory_xact_lock_shared(4243,1); return (select v from iso_a where k=1); end $$;
create function iso_note() returns trigger language plpgsql as $$ declare c int; n int; begin
c := iso_calm(); select v into n from iso_a where k=1;
insert into iso_log values (coalesce(new.k,old.k),tg_op,tg_name,c,n); return null; end $$;
create trigger iso_row after insert or update or delete on iso_fire for each row execute function iso_note();
create table iso_parent(k int primary key, v int);
create table iso_cascade(id int primary key, k int references iso_parent on delete cascade on update cascade, v int);
create table iso_null(id int primary key, k int references iso_parent on delete set null on update set null, v int);
create trigger iso_row after update or delete on iso_cascade for each row execute function iso_note();
create table iso_end(k int primary key, v int);
create table iso_box(n int, x xid8 default pg_current_xact_id());
create function iso_finish() returns trigger language plpgsql as $$ declare c int; n int; begin
c := iso_calm(); if new.v > 0 then update iso_a set v=v+new.v where k=1; end if;
select v into n from iso_a where k=1;
insert into iso_log values (new.k,tg_op,(select count(*) from iso_log)::text,c,n); return null; end $$;
create function iso_add(n int, more int) returns int language plpgsql as $$ declare c int; o int; begin
c := iso_calm(); select v into o from iso_a where k=1;
update iso_pair set v=v+more where k=n returning v into c; insert into iso_log values (n,'add',null,c,o); return c; end $$;
create procedure iso_step(n int, inout more int) language plpgsql as $$ begin more := iso_add(n,more); end $$;
create constraint trigger iso_end after insert on iso_end initially deferred for each row execute function iso_finish()
"""
CLEAN = ("drop procedure iso_step(int,int); drop function iso_add(int,int); drop table iso_box; drop table iso_end; drop function iso_finish(); drop table iso_cascade; drop table iso_null; drop table iso_parent; drop table iso_fire; drop table iso_log; "
         "drop function iso_note(); drop function iso_calm(); drop view iso_view; drop view iso_over; drop table iso_part; drop table iso_trig; drop function iso_bump(); drop function iso_total(); drop function iso_move(); drop table iso_child; drop table iso_defer; "
         "drop table iso_pair; drop sequence iso_counter; drop role iso_reader; drop sequence iso_seq; "
         "drop table iso_serial; drop table iso_ident; drop table iso_room; drop table iso_hash; drop table iso_late; "
         "drop table iso_a; drop table iso_b; drop table iso_c")
RESET = ("delete from iso_box; delete from iso_end; delete from iso_room; delete from iso_hash; delete from iso_late; insert into iso_room values (9,'[1,3)'); "
         "delete from iso_cascade; delete from iso_null; delete from iso_parent; delete from iso_fire; "
         "delete from iso_defer; delete from iso_child; delete from iso_pair; "
         "insert into iso_pair values (1,40,'a'),(2,60,'b'),(11,-99,'hidden'); "
         "delete from iso_a; delete from iso_b; delete from iso_c; "
         "delete from iso_part; delete from iso_trig; insert into iso_part values (1,40),(11,40); insert into iso_trig values (1,40); "
         "insert into iso_a values (1,40); insert into iso_b values (1,60); insert into iso_c values (1,50); "
         "insert into iso_parent values (1,1),(2,2),(3,3); insert into iso_cascade values (1,1,10),(2,2,20); "
         "insert into iso_null values (1,1,10),(2,2,20); insert into iso_fire values (1,1),(2,2); delete from iso_log")
VISIBLE = "select k,v from iso_pair where k<10 order by k"
BALANCE = "select sum(v) from iso_pair where k<10"

# Every permutation reads in the gap between the two changes, after
# both changes but before the decision, and again from both cuts.
WRITES = {
    "transfer": ("update iso_pair set v=30 where k=1", "update iso_pair set v=70 where k=2"),
    "motion": ("update iso_pair set k=3,v=30 where k=1", "update iso_pair set k=4,v=70 where k=2"),
    "reuse": ("delete from iso_pair where k=1", "insert into iso_pair values(1,30,'x'); update iso_pair set v=70 where k=2"),
    "rewind": ("savepoint s; update iso_pair set v=700 where k=1",
               "rollback to s; update iso_pair set v=35 where k=1; update iso_pair set v=65 where k=2"),
    "grow": ("update iso_pair set v=30,payload=repeat('a',5100) where k=1",
             "update iso_pair set v=70,payload=repeat('b',5100) where k=2"),
}
READS = {
    "heap": VISIBLE,
    "point": "select k,v from iso_pair where k in (1,2,3,4) order by k",
    "secondary": "select v,k from iso_pair where v>=0 order by v desc",
    "join": "select a.v,b.v,a.v+b.v from iso_pair a join iso_pair b on b.k=a.k+1",
    "subplan": "select v,(select sum(v) from iso_pair where k<10) from iso_pair where k<10 order by v",
    "call": "select iso_total()",
    "nested_policy": "select iso_total(),v from iso_pair order by v",
    "portal": VISIBLE,
    "gc": BALANCE,
}


def joined_locks():
    """Row locks over outer joins, subqueries and views."""
    held = [("s", "select v from iso_a for update skip locked"), ("s", "select v from iso_b for update skip locked")]
    probes = {
        "left": "select a.v,b.v from iso_a a left join iso_b b on b.k=a.k and b.v<a.v+50 where a.v<100 for update of a",
        "right": "select a.v,b.v from iso_b b right join iso_a a on b.k=a.k and b.v<a.v+50 where a.v<100 for update of a",
        "reduced": "select a.v,b.v from iso_b b left join iso_a a on b.k=a.k and b.v<a.v+50 where a.v<100 for update",
        "nested": "select a.v,b.v,c.v from iso_c c join (iso_a a left join iso_b b on b.k=a.k and b.v<a.v+50) on a.k=c.k for update of a",
        "derived": "select b.v,s.w from iso_b b join (select k,v+1 as w from iso_a where v<100) s on s.k=b.k for update",
        "derived_left": "select s.w,b.v from (select k,v+1 as w from iso_a where v<100) s left join iso_b b on b.v<s.w+50 for update of s",
        "view": "select amount,b.v from iso_view x left join iso_b b on b.k=x.k for update of x",
        "limited": "select s.v from (select v from iso_a where v<100 order by v limit 1) s for update",
        "grouped": "select a.v,s.n from iso_a a join (select k,count(*) n from iso_b group by k) s on s.k=a.k where a.v<100 for update of a",
        "lateral": "select a.v,s.v from iso_a a cross join lateral (select b.v from iso_b b where b.v<a.v+50) s for update",
        "values": "select a.v,x from iso_a a join (values (1,7)) t(k,x) on t.k=a.k where a.v<100 for update",
    }
    changes = {"kept": "update iso_a set v=41 where k=1", "unmatched": "update iso_a set v=5 where k=1",
               "dropped": "update iso_a set v=500 where k=1", "deleted": "delete from iso_a where k=1"}
    for name, probe in probes.items():
        yield f"joined/{name}/held", [("r", "begin"), ("r", probe), *held, ("r", "rollback")]
        for label, change in changes.items():
            yield f"joined/{name}/{label}", [("w", "begin"), ("w", change), ("r", "begin"), ("r", "@wait " + probe),
                                             ("w", "commit"), ("r", "@drain"), *held, ("r", "rollback")]
        yield f"joined/{name}/repeatable", [("r", RR), ("r", "select v from iso_a"), ("w", changes["kept"]), ("r", probe),
                                            ("r", "rollback")]


def schedules():
    for write, (first, second) in WRITES.items():
        for read, probe in READS.items():
            steps = []
            if read == "nested_policy":
                steps += [("r", "set role iso_reader"), ("s", "set role iso_reader")]
            steps += [("r", "begin"), ("s", RR), ("w", "begin"), ("w", first),
                      ("r", probe), ("s", probe), ("r", BALANCE)]
            if read == "portal":
                steps += [("r", "@open"), ("s", "@open")]
            steps += [("w", second), ("s", BALANCE), ("r", probe), ("w", "commit")]
            if read == "gc":
                steps += [("w", "update iso_pair set v=v+1 where k<10; update iso_pair set v=v-1 where k<10"),
                          ("w", "vacuum iso_pair")]
            if read == "portal":
                steps += [("r", VISIBLE), ("w", "vacuum iso_pair"),
                          ("r", "@resume"), ("s", "@resume")]
            steps += [("r", probe), ("s", probe), ("r", BALANCE), ("s", BALANCE),
                      ("r", "commit"), ("s", "commit"), ("s", VISIBLE)]
            yield write + "/" + read, steps

    for level, begin in [("rc", "begin"), ("rr", RR), ("ru", "begin isolation level read uncommitted")]:
        for anomaly, change in [("phantom", "insert into iso_pair values(5,9,'new')"),
                                ("lost_row", "delete from iso_pair where k=2"),
                                ("nonrepeatable", "update iso_pair set v=42 where k=1")]:
            yield level + "/" + anomaly, [("r", begin), ("r", PAIR), ("w", change),
                                         ("r", PAIR), ("r", "commit")]
        yield level + "/first_read", [("r", begin), ("w", "update iso_pair set v=41 where k=1"),
                                       ("r", PAIR), ("r", "rollback")]
        yield level + "/own", [("r", begin), ("r", "savepoint x"), ("r", PAIR),
                                ("r", "update iso_pair set v=v+1 where k=1"), ("r", PAIR),
                                ("s", PAIR), ("r", "rollback to x"), ("r", PAIR), ("r", "commit")]
        yield level + "/conflict", [("r", begin), ("r", PAIR), ("w", "update iso_pair set v=42 where k=1"),
                                     ("r", "update iso_pair set v=v+1 where k=1 returning v"), ("r", "rollback")]
    yield "call_writes", [("r", RR), ("w", "begin"), ("w", "select iso_move()"),
                          ("r", VISIBLE), ("w", "update iso_pair set v=v+10 where k=2"),
                          ("w", "commit"), ("r", VISIBLE), ("s", VISIBLE), ("r", "commit")]
    yield "fk_own_parent", [("w", "begin"), ("w", "insert into iso_pair values(3,10,'new')"),
                            ("w", "insert into iso_child values(3)"), ("r", "select * from iso_child"),
                            ("w", "select v from iso_pair join iso_child using(k)"), ("w", "rollback"),
                            ("r", "select count(*) from iso_child")]
    yield "sequence_abort", [("r", RR), ("r", "select last_value from iso_counter"),
                             ("w", "begin"), ("w", "select nextval('iso_counter')"),
                             ("w", "select nextval('iso_counter')"), ("r", "select last_value from iso_counter"),
                             ("w", "rollback"), ("r", "select last_value from iso_counter"), ("r", "commit")]
    yield "prepared", [("r", "prepare cut as select k,v from iso_pair where k<10 order by k"),
                       ("w", "begin"), ("w", "delete from iso_pair"), ("r", "execute cut"),
                       ("w", "commit"), ("r", "execute cut")]
    yield "abort", [("w", "begin"), ("w", "delete from iso_pair"), ("r", TOTAL),
                    ("w", "rollback"), ("r", TOTAL)]
    yield "disconnect", [("w", "begin"), ("w", "delete from iso_pair"), ("w", "@disconnect"), ("r", PAIR)]
    yield "set", [("r", "begin"), ("r", "set transaction isolation level repeatable read"),
                  ("r", PAIR), ("s", "delete from iso_pair"), ("r", PAIR), ("r", "commit")]
    yield "error_mark", [("r", RR), ("r", "savepoint x"), ("r", PAIR), ("r", "select 1/0"),
                         ("r", "rollback to x"), ("w", "delete from iso_pair"), ("r", PAIR), ("r", "commit")]
    # An error gives up what was locked since the last savepoint, before the client says anything.
    for level, begin in [("rc", "begin"), ("rr", RR)]:
        for kind, take, probe in [
                ("row", "update iso_pair set v=77 where k=1", "update iso_pair set v=v+1 where k=1"),
                ("alter", "alter table iso_a add more int", "insert into iso_a values (71,1)"),
                ("index", "create index iso_a_v on iso_a(v)", "insert into iso_a values (72,1)"),
                ("table", "lock table iso_a in access exclusive mode", "select count(*) from iso_a where k>70"),
                ("missing", "drop view iso_none", "select count(*) from iso_a where k>70")]:
            fail = [] if kind == "missing" else [("r", "select 1/0")]
            yield f"error_frees/{level}/{kind}", [("r", begin), ("r", "savepoint x"), ("r", take), *fail, ("w", probe),
                ("r", "select 1"), ("r", "rollback to x"), ("r", "select k from iso_pair where k=2 for update"), ("r", "commit"),
                ("s", PAIR), ("s", "select k from iso_a where k>70"), ("s", "delete from iso_a where k>70")]
        nowait = "select k from iso_pair where k=%d for update nowait"
        yield f"error_frees/{level}/nested", [("r", begin), ("r", "savepoint x"), ("r", "update iso_pair set v=77 where k=1"),
            ("r", "savepoint y"), ("r", "update iso_pair set v=78 where k=2"), ("r", "select 1/0"), ("w", nowait % 1),
            ("w", nowait % 2), ("r", "rollback to x"), ("w", nowait % 1), ("r", PAIR), ("r", "commit"), ("s", PAIR)]


    row = "select k from iso_pair where k=1 for "
    modes = ["key share", "share", "no key update", "update"]
    for first in modes:
        for second in modes:
            yield f"matrix/{first}/{second}", [
                ("r", "begin"), ("r", row + first), ("s", row + second + " nowait"),
                ("s", row + second + " skip locked"), ("r", "rollback")]
    change = "update iso_pair set v=v+1 where k=1"
    other = "update iso_pair set v=v+1 where k=2"
    for level in ("begin", RR):
        yield "disjoint/" + level, [("r", level), ("s", level), ("s", PAIR), ("r", change),
            ("s", other), ("w", PAIR), ("s", "commit"), ("r", PAIR), ("r", "commit"), ("w", PAIR)]
        for label, probe in [
            ("assign", change + " returning v"),
            ("filter", "delete from iso_pair where v=40 returning k"),
            ("lock", "select v from iso_pair where k=1 for update"),
            ("join", "select a.v,b.v from iso_pair a join iso_pair b on b.k=a.k+1 where a.k=1 for update of a"),
        ]:
            yield label + "/" + level, [("r", level), ("r", PAIR), ("w", "begin"), ("w", change),
                ("r", "@wait " + probe), ("w", "commit"), ("r", "@drain"), ("r", "rollback")]
    ins = "insert into iso_pair values(3,10,'x')"
    child = "insert into iso_child values(1)"
    delete = "delete from iso_pair where k=1"
    for decision in ("commit", "rollback"):
        yield "deferred/" + decision, [
            ("w", "begin"), ("w", delete), ("r", "begin"), ("r", "insert into iso_defer values(1)"),
            ("r", "@wait commit"), ("w", decision), ("r", "@drain"), ("s", "select k from iso_defer")]
        for label, first, second in [
            ("upsert", ins, ins + " on conflict(k) do update set v=iso_pair.v+1 returning v"),
            ("unique", ins, ins), ("fk-parent", delete, child), ("fk-child", child, delete),
            ("table", "lock table iso_pair in share mode", change),
            ("upgrade", row + "share", row + "update"),
            ("moving", "update iso_pair set payload=repeat('x',5200),v=99 where k=1", change+" returning v"),
            ("vanished", delete, change+" returning v"),
            ("fk-upgrade", "update iso_pair set payload='z' where k=1; " + delete, child),
            ("fk-rekey", "update iso_pair set payload='z' where k=1; update iso_pair set k=5 where k=1", child),
            ("fk-relock", "update iso_pair set payload='z' where k=1; " + row + "update", child),
        ]:
            yield label + "/" + decision, [("w", "begin"), ("w", first),
                ("r", "@wait " + second), ("w", decision), ("r", "@drain"), ("s", PAIR)]
    yield "fk-convert", [("w","begin"),("w","update iso_pair set payload='z' where k=1"),
        ("r","begin"),("r",child),("w","@wait "+delete),("r","commit"),("w","@drain"),
        ("w","rollback"),("s",PAIR),("s","select k from iso_child")]
    yield "skip/limit", [("r","begin"),("r",row+"update"),
        ("s","select k from iso_pair order by k limit 1 for update skip locked"),("r","rollback")]
    yield from joined_locks()
    yield "timeout", [("r","begin"),("r",change),("s","set lock_timeout='60ms'"),("s",change),("r","rollback")]
    yield "downgrade", [("r","begin"),("r",row+"share"),("r","savepoint x"),("r",row+"update"),
        ("r","rollback to x"),("s",row+"share nowait"),("s",row+"update nowait"),("r","rollback")]
    rooms = "select room, during from iso_room order by room, during"
    for decision in ("commit", "rollback"):
        for label, first, second, probe in [
            ("exclude-gist", "insert into iso_room values (1,'[1,5)')", "insert into iso_room values (1,'[3,8)')", rooms),
            ("exclude-hash", "insert into iso_hash values (1)", "insert into iso_hash values (1)", "select k from iso_hash"),
            ("exclude-move", "update iso_room set during='[20,30)' where room=9", "insert into iso_room values (9,'[25,26)')", rooms),
            ("exclude-delete", "delete from iso_room where room=9", "insert into iso_room values (9,'[2,4)')", rooms),
            ("exclude-vacate", "update iso_room set during='[20,30)' where room=9", "insert into iso_room values (9,'[1,2)')", rooms),
        ]:
            yield label + "/" + decision, [("w", "begin"), ("w", first),
                ("r", "@wait " + second), ("w", decision), ("r", "@drain"), ("s", probe)]
        yield "exclude-deferred/" + decision, [("w", "begin"), ("w", "insert into iso_late values ('[1,5)')"),
            ("r", "begin"), ("r", "insert into iso_late values ('[3,8)')"), ("r", "@wait commit"),
            ("w", decision), ("r", "@drain"), ("s", "select r from iso_late order by r")]
    yield "exclude-disjoint", [("w", "begin"), ("w", "insert into iso_room values (1,'[1,5)')"),
        ("r", "insert into iso_room values (1,'[5,8)')"), ("r", "insert into iso_room values (2,'[1,5)')"),
        ("r", "insert into iso_room values (9,'[3,4)')"), ("w", "commit"), ("s", rooms)]
    yield "exclude-own", [("r", "begin"), ("r", "insert into iso_room values (1,'[1,5)')"),
        ("r", "savepoint x"), ("r", "insert into iso_room values (1,'[2,3)')"), ("r", "rollback to x"),
        ("r", "insert into iso_room values (1,'[5,6)')"), ("s", "insert into iso_room values (2,'[1,9)')"),
        ("r", "commit"), ("s", rooms)]
    room = lambda r, span: f"insert into iso_room values ({r},'{span}')"
    # Two waiters on one owner proceed independently once it rolls back.
    yield "exclude-waiters", [("w", "begin"), ("w", room(1, "[1,10)")), ("r", "begin"),
        ("r", "@wait " + room(1, "[2,3)")), ("s", "begin"), ("s", "@wait " + room(1, "[5,6)")),
        ("w", "rollback"), ("r", "@drain"), ("s", "@drain"), ("r", "@wait " + room(1, "[5,7)")),
        ("s", "commit"), ("r", "@drain"), ("r", "rollback"), ("w", rooms)]
    yield "exclude-timeout", [("w", "begin"), ("w", room(1, "[1,5)")),
        ("s", "set lock_timeout='60ms'"), ("s", room(1, "[3,8)")), ("s", "reset lock_timeout"),
        ("s", "set statement_timeout='60ms'"), ("s", room(1, "[2,3)")), ("s", "reset statement_timeout"),
        ("w", "commit"), ("s", rooms)]
    yield "exclude-deadlock", [("r", "set deadlock_timeout='200ms'"), ("r", "begin"), ("s", "begin"),
        ("r", room(1, "[1,5)")), ("s", room(2, "[1,5)")), ("r", "@wait " + room(2, "[3,8)")),
        ("s", "@wait " + room(1, "[3,8)")), ("r", "@drain"), ("s", "@drain"), ("s", "commit"),
        ("r", "rollback"), ("w", rooms)]
    yield "exclude-savepoint", [("r", "begin"), ("r", room(1, "[0,1)")), ("r", "savepoint x"),
        ("r", room(1, "[1,5)")), ("s", "@wait " + room(1, "[3,8)")), ("r", "rollback to x"),
        ("s", "@drain"), ("r", room(1, "[20,21)")), ("r", "commit"), ("w", rooms)]
    yield "deadlock", [("r","set deadlock_timeout='200ms'"),("r","begin"),("s","begin"),
        ("r",change),("s",other),("r","@wait "+other),("s","@wait "+change),
        ("r","@drain"),("s","@drain"),("s","commit"),("r","rollback"),("w",PAIR)]
    yield from counters()
    yield from upserts()
    yield from arbiters()
    yield from merges()
    yield from writers()
    yield from bulk_updates()
    yield from bulk_deletes()
    yield from bulk_inserts()
    yield from bulk_rekeys()
    yield from temporaries()
    yield from layers()
    yield from fires()
    yield from finishes()
    yield from routines()
    yield from cascades()
    yield from cursors()
    yield from xids()
    yield from waits()
    yield from advisory()
    yield from soft_deadlocks()
    yield from late_parents()
    yield from notifications()
    yield from definitions()
    yield from open_definitions()
    yield from open_alterations()
    yield from two_databases()
    yield from open_partitions()
    yield from open_refreshes()
    yield from open_callers()
    yield from open_indexes()
    yield from serializable()
    yield from keyed()
    yield from hot()


def hot():
    """Who waits for a row, a key or a parent goes on from the commit it waited for, and never back behind it."""
    levels = {"rc": "begin", "rr": RR, "ser": "begin isolation level serializable"}
    add, row = "update iso_pair set v=v+1 where k=1", "select v from iso_pair where k=1 for "
    both = "update iso_pair set v=v+1 where k in (1,2)"
    gone, new = "delete from iso_pair where k=1", "insert into iso_pair values(3,10,'x')"
    parent = "select v from iso_parent where k=3"
    cases = {
        "update": (both, add + " returning v"), "delete": (both, gone + " returning v"),
        "deleted": (gone, add + " returning v"), "nomatch": (both, "update iso_pair set v=0 where k=1 and v=40"),
        "lock": (both, row + "update"), "share": (both, row + "share"),
        "insert": (new, new), "nothing": (new, new + " on conflict do nothing"),
        "upsert": (new, new + " on conflict(k) do update set v=iso_pair.v+1 returning v"),
        "reinsert": (gone, "insert into iso_pair values(1,7,'y') returning v"),
        "parent_deleted": ("delete from iso_parent where k=3", "insert into iso_cascade values(3,3,30)"),
        "parent_moved": ("update iso_parent set k=4 where k=3", "insert into iso_cascade values(3,3,30)"),
        "child_added": ("insert into iso_cascade values(3,3,30)", "delete from iso_parent where k=3"),
    }
    for level, begin in levels.items():
        for label, (first, second) in cases.items():
            # The old snapshot still sees the row that has the same key.
            seen = PAIR + ",v" if label == "reinsert" else PAIR
            for decision in ("commit", "rollback"):
                yield f"hot/{level}/{label}/{decision}", [("w", "begin"), ("w", first), ("r", begin), ("r", "@wait " + second),
                    ("w", decision), ("r", "@drain"), ("r", seen), ("r", parent), ("r", "commit"), ("s", PAIR),
                    ("s", "select id,k,v from iso_cascade order by id")]
        # Those that don't wait, before the commit and right after it.
        for label, probe in [("nowait", row + "update nowait"), ("skip", row + "update skip locked")]:
            yield f"hot/{level}/{label}", [("w", "begin"), ("w", both), ("r", begin), ("s", probe), ("w", "commit"),
                ("r", probe), ("r", PAIR), ("r", "commit"), ("s", probe)]
        yield f"hot/{level}/savepoint", [("w", "begin"), ("w", both), ("r", begin), ("r", "savepoint x"),
            ("r", "@wait " + add + " returning v"), ("w", "commit"), ("r", "@drain"), ("r", "rollback to x"), ("r", PAIR),
            ("r", add + " returning v"), ("r", "commit"), ("s", PAIR)]

    # One after the other, each from the state that the one before left.
    yield "hot/rc/chain", [("w", "begin"), ("w", add), ("r", "begin"), ("r", "@wait " + add + " returning v"),
        ("w", "commit"), ("r", "@drain"), ("s", "begin"), ("s", "@wait " + add + " returning v"), ("r", "commit"),
        ("s", "@drain"), ("s", PAIR), ("s", "commit"), ("w", PAIR)]


def keyed():
    """A session reads by key with a prepared statement, while others change
    the row, the table and the rights. Its next execution shows each change."""
    keep, key = ("r", "@keep select v from iso_a where k=$1"), ("r", "@key 1")
    yield "keyed/rows", [keep, key, key, ("w", "begin"), ("w", "update iso_a set v=41 where k=1"), key, ("w", "commit"), key,
        ("w", "begin"), ("w", "delete from iso_a where k=1"), key, ("w", "rollback"), key, ("w", "delete from iso_a where k=1"), key,
        ("w", "insert into iso_a values (1,43)"), key, ("w", "update iso_a set k=2 where k=1"), key, ("r", "@key 2"),
        ("r", RR), key, ("w", "update iso_a set k=1,v=44"), key, ("r", "commit"), key]
    yield "keyed/rights", [("s", "grant select on iso_a to iso_reader"), ("r", "set role iso_reader"), keep, key, key,
        ("s", "revoke select on iso_a from iso_reader"), key, key, ("s", "grant select on iso_a to iso_reader"), key, key,
        ("s", "begin"), ("s", "revoke select on iso_a from iso_reader"), ("s", "commit"), key, ("r", "reset role"), key, key]
    yield "keyed/policy", [("s", "grant select on iso_a to iso_reader"), ("r", "set role iso_reader"), keep, key, key,
        ("s", "alter table iso_a enable row level security"), key, ("s", "create policy iso_some on iso_a using (v>40)"), key,
        ("s", "update iso_a set v=41 where k=1"), key, ("s", "drop policy iso_some on iso_a"), key,
        ("s", "alter table iso_a disable row level security"), key, key, ("s", "revoke select on iso_a from iso_reader"), key]
    yield "keyed/type", [keep, key, key, ("s", "alter table iso_a alter column v type bigint"), key, key,
        ("s", "alter table iso_a alter column v type int"), key, key]
    yield "keyed/index", [("s", "create table iso_new(k int primary key, v int)"), ("s", "insert into iso_new values (1,1)"),
        ("r", "@keep select v from iso_new where k=$1"), key, key, ("s", "alter table iso_new drop constraint iso_new_pkey"),
        ("s", "insert into iso_new values (1,1)"), key, key, ("s", "drop table iso_new"), key,
        ("s", "create table iso_new(k int primary key, v int)"), key, ("s", "insert into iso_new values (1,7)"), key, key, ("s", "drop table iso_new")]
    yield "keyed/swap", [("s", "create table iso_new(k int primary key, v int)"), ("s", "insert into iso_new values (1,1)"),
        ("r", "@keep select v from iso_new where k=$1"), key, key, ("s", "begin"), ("s", "alter table iso_new rename to iso_new2"),
        ("s", "create table iso_new(k int primary key, v int)"), ("s", "insert into iso_new values (1,2)"), ("s", "commit"), key, key,
        ("s", "drop table iso_new"), ("s", "drop table iso_new2")]
    for name, change in {"lock": "lock table iso_a in access exclusive mode", "truncate": "truncate iso_a",
                         "column": "alter table iso_a add column more int"}.items():
        yield "keyed/" + name, [keep, key, key, ("w", "begin"), ("w", change), ("r", "@wait @key 1"), ("w", "rollback"), ("r", "@drain"), key]
    yield "keyed/shared", [keep, key, key, ("w", "begin"), ("w", "lock table iso_a in exclusive mode"), key, ("w", "commit"), key]


def definitions():
    """New objects stay private until COMMIT, beside other sessions' work."""
    make = "create table iso_new(k int primary key, v serial)"
    other = "create table iso_new2(k int primary key, v text default 'x')"
    there = "select to_regclass('iso_new') is not null, to_regclass('iso_new2') is not null"
    row = "insert into iso_new values(1)"
    first, second = "update iso_pair set v=41 where k=1", "update iso_pair set v=59 where k=2"
    drop, drop_both = "drop table iso_new", "drop table iso_new, iso_new2"
    patient, quick = "set deadlock_timeout='10s'", "set deadlock_timeout='100ms'"
    for level in ("begin", RR):
        yield "define/disjoint/" + level, [("r", level), ("r", make), ("s", level), ("s", other), ("r", row),
            ("s", "insert into iso_new2 values(1)"), ("w", first), ("w", there), ("r", there), ("s", there),
            # Not to_regclass: PostgreSQL may answer it from a name cache older than the commit.
            ("r", "commit"), ("w", there), ("s", VISIBLE), ("s", "insert into iso_new2 values(2,'y')"),
            ("s", "commit"), ("w", "select * from iso_new, iso_new2 order by 3"), ("w", drop_both)]
        yield "define/writer/" + level, [("r", level), ("r", make), ("r", first), ("w", "begin"), ("w", second),
            ("w", "commit"), ("r", row), ("r", VISIBLE), ("r", "commit"), ("s", VISIBLE), ("s", drop)]
        yield "define/beside_writer/" + level, [("w", level), ("w", first), ("s", make), ("w", second), ("s", row),
            ("w", VISIBLE), ("w", "commit"), ("s", VISIBLE), ("s", drop)]
        yield "define/savepoint/" + level, [("r", level), ("r", "savepoint x"), ("r", make), ("r", row),
            ("r", "rollback to x"), ("r", there), ("s", other), ("r", "create table iso_new(a text)"),
            ("r", "insert into iso_new values('b')"), ("r", "savepoint y"), ("r", "alter table iso_new add b int default 7"),
            ("r", "select * from iso_new"), ("r", "rollback to y"), ("r", "select * from iso_new"), ("r", "commit"),
            ("s", "select * from iso_new"), ("s", drop_both)]
    for kind, sql, gone in [("table", make, drop), ("view", "create view iso_new as select 1 as a", "drop view iso_new"),
                            ("sequence", "create sequence iso_new", "drop sequence iso_new"),
                            ("type", "create type iso_new as enum('a')", "drop type iso_new"),
                            ("schema", "create schema iso_new", "drop schema iso_new")]:
        for decision in ("commit", "rollback"):
            yield f"define/same_{kind}/{decision}", [("w", "begin"), ("w", sql), ("s", first), ("r", "@wait " + sql),
                ("w", decision), ("r", "@drain"), ("s", gone)]
    yield "define/same_multirange", [("w", "begin"),
        ("w", "create type iso_new as range(subtype=int4, multirange_type_name=iso_new2)"),
        ("r", "@wait create type iso_new2 as enum('a')"), ("w", "rollback"), ("r", "@drain"), ("s", "drop type iso_new2")]
    yield "define/snapshot", [("r", RR), ("r", PAIR), ("s", other), ("r", make), ("r", row), ("r", "commit"),
        ("s", "select * from iso_new, iso_new2"), ("s", drop_both)]
    yield "define/same_name_savepoint", [("w", "begin"), ("w", "savepoint x"), ("w", make), ("r", "@wait " + make),
        ("w", "rollback to x"), ("r", "@drain"), ("w", "commit"), ("s", there), ("s", drop)]
    yield "define/disconnect", [("w", "begin"), ("w", make), ("r", "@wait " + make), ("w", "@disconnect"),
        ("r", "@drain"), ("s", drop)]
    yield "define/index", [("r", "begin"), ("r", "create table iso_new as select n%2 as k, n from generate_series(1,4) n"),
        ("s", other), ("r", "savepoint x"), ("r", "create unique index iso_newk on iso_new(k)"), ("r", "rollback to x"),
        ("r", "create index iso_newk on iso_new(k)"), ("r", "create unique index iso_newn on iso_new(n)"),
        ("r", "select n from iso_new where k=1 order by n"), ("r", "drop index iso_newk"), ("s", first),
        ("r", "alter table iso_new add primary key (n)"), ("r", "commit"),
        ("s", "select count(*) from pg_indexes where tablename='iso_new'"), ("s", "insert into iso_new values(1,4)"), ("s", drop_both)]
    yield "define/chain", [("r", "begin"), ("r", "create schema iso_new"), ("r", "create type iso_new.mood as enum('a','b')"),
        ("r", "create table iso_new.t(k int primary key, m iso_new.mood check (m<>'b'))"), ("s", other),
        ("r", "create table iso_new.u(k int references iso_new.t)"), ("r", "insert into iso_new.t values(1,'a')"),
        ("r", "insert into iso_new.u values(1)"), ("r", "create view iso_new.v as select m from iso_new.t join iso_new.u using(k)"),
        ("s", "insert into iso_new2 values(1)"), ("r", "alter table iso_new.u rename to w"), ("r", "select * from iso_new.v"),
        ("r", "commit"), ("s", "select * from iso_new.v"), ("s", "drop table iso_new2; drop view iso_new.v; drop table iso_new.w; "
         "drop table iso_new.t; drop type iso_new.mood; drop schema iso_new")]
    yield "define/dropped", [("r", "begin"), ("r", make), ("r", row), ("s", other), ("r", drop), ("r", there), ("r", "commit"),
        ("s", there), ("s", "drop table iso_new2")]
    full = "@wait vacuum full iso_a"
    for level, begin in [("rc", "begin"), ("rr", RR)]:
        yield f"vacuum_full/{level}/cursor", [("r", begin), ("r", "declare c cursor for select k,v from iso_a order by k"), ("r", "fetch c"),
            ("w", full), ("r", "fetch c"), ("r", "commit"), ("w", "@drain"), ("s", "select k,v from iso_a order by k")]
        yield f"vacuum_full/{level}/write", [("r", begin), ("r", "select k,v from iso_a order by k"), ("w", full),
            ("r", "update iso_a set v=v+1 where k=1 returning v"), ("r", "rollback"), ("w", "@drain"),
            ("s", "update iso_a set v=v where k=1 returning v"), ("s", "select k,v from iso_a order by k")]
    yield "vacuum_full/holds", [("r", "begin"), ("r", "update iso_a set v=v+1 where k=1"), ("w", full), ("r", "commit"), ("w", "@drain"),
        ("s", "select k,v from iso_a order by k"), ("s", "update iso_a set v=v-1 where k=1")]
    yield "deadlock/names", [("r", patient), ("s", quick), ("r", "begin"), ("s", "begin"), ("r", make), ("s", other),
        ("r", "@wait " + other), ("s", make), ("r", "@drain"), ("s", "rollback"), ("r", "commit"), ("s", there), ("s", drop_both)]


def open_definitions():
    """Functions, triggers, grants, comments and replacements beside other transactions."""
    quiet = "set client_min_messages=error"
    def migration(name, tag):
        body = "begin new.v := new.v + 1; return new; end"
        return [f"create table {name}(k int primary key, v int)",
                f"create function {name}_f() returns trigger language plpgsql as $$ {body} $$",
                f"create trigger {name}_t before insert on {name} for each row execute function {name}_f()",
                f"grant select on {name} to iso_reader",
                f"comment on table {name} is '{tag}'",
                f"create policy {name}_p on {name} using (true)",
                f"alter table {name} enable row level security",
                f"insert into {name} values(1,1)"]
    seen = ("select v, obj_description('iso_new'::regclass), has_table_privilege('iso_reader','iso_new','select') "
            "from iso_new")
    seen2 = seen.replace("iso_new", "iso_new2")
    drop = "drop table iso_new, iso_new2; drop function iso_new_f(); drop function iso_new2_f()"
    for level in ("begin", RR):
        for first, second in (("r", "s"), ("s", "r")):
            steps = [("r", level), ("s", level)]
            for a, b in zip(migration("iso_new", "r"), migration("iso_new2", "s")):
                steps += [("r", a), ("s", b)]
            yield f"open/migrations/{first}_first/{level}", steps + [(first, "commit"), (second, "commit"),
                ("w", seen), ("w", seen2), ("w", drop)]
        # Changes of older objects too.
        yield "open/migrations/older/" + level, [("r", level), ("s", level), ("r", "create table iso_new(k int)"),
            ("s", "create table iso_new2(k int)"), ("r", "grant select on iso_a to iso_reader"),
            ("s", "grant select on iso_b to iso_reader"), ("r", "comment on table iso_b is 'r'"),
            ("s", "comment on table iso_c is 's'"),
            ("r", "create trigger iso_new_t before update on iso_new for each row execute function iso_bump()"),
            ("s", "create function iso_new_f() returns int language sql as 'select 1'"),
            ("r", "commit"), ("s", "commit"),
            ("w", "select has_table_privilege('iso_reader','iso_a','select'), "
                  "has_table_privilege('iso_reader','iso_b','select'), obj_description('iso_b'::regclass), "
                  "obj_description('iso_c'::regclass), iso_new_f()"),
            ("w", "revoke select on iso_a from iso_reader; revoke select on iso_b from iso_reader; "
                  "comment on table iso_b is null; comment on table iso_c is null; "
                  "drop table iso_new, iso_new2; drop function iso_new_f()")]
    f = "create function iso_new_f(a int) returns int language sql as 'select {}'"
    g = "create or replace function iso_new_f(a int) returns int language sql as 'select {}'"
    text = "create function iso_new_f(a text) returns int language sql as 'select 9'"
    call = "select iso_new_f(1)"
    for decision in ("commit", "rollback"):
        for kind, sql in (("create", f), ("replace_new", g)):
            yield f"open/same_function/{kind}/{decision}", [("w", "begin"), ("w", f.format(1)), ("s", "begin"),
                ("s", text), ("r", "@wait " + sql.format(2)), ("w", decision), ("r", "@drain"), ("s", "commit"),
                ("w", call), ("w", "drop function iso_new_f(int); drop function iso_new_f(text)")]
        yield "open/replace_function/" + decision, [("s", f.format(1)), ("w", "begin"), ("w", g.format(2)),
            ("s", call), ("w", call), ("r", "begin"), ("r", "create table iso_new(k int)"),
            ("r", "@wait " + g.format(3)), ("w", decision), ("r", "@drain"), ("r", "commit"), ("s", call),
            ("s", quiet), ("s", "drop table if exists iso_new; drop function iso_new_f(int)")]
        yield "open/replace_view/" + decision, [("s", "create view iso_new as select 1 as a"), ("w", "begin"),
            ("w", "create or replace view iso_new as select 2 as a"),
            ("r", "@wait create or replace view iso_new as select 3 as a"), ("w", decision), ("r", "@drain"),
            ("s", "select * from iso_new"), ("s", "drop view iso_new")]
        yield "open/same_comment/" + decision, [("w", "begin"), ("w", "comment on table iso_a is 'w'"),
            ("r", "@wait comment on table iso_a is 'r'"), ("w", decision), ("r", "@drain"),
            ("s", "select obj_description('iso_a'::regclass)"), ("s", "comment on table iso_a is null")]
        yield "open/same_grant/" + decision, [("w", "begin"), ("w", "grant select on iso_a to iso_reader"),
            ("s", "grant select on iso_b to iso_reader"),
            ("r", "@wait grant insert on iso_a to iso_reader"), ("w", decision), ("r", "@drain"),
            ("s", "select has_table_privilege('iso_reader','iso_a','select'), "
                  "has_table_privilege('iso_reader','iso_a','insert')"),
            ("s", "revoke all on iso_a from iso_reader; revoke select on iso_b from iso_reader")]
    read = "select k from iso_a"
    yield "open/revoke", [("s", "grant select on iso_a to iso_reader"), ("w", "set role iso_reader"), ("w", "begin"),
        ("w", read), ("r", "begin"), ("r", "revoke select on iso_a from iso_reader"), ("w", read),
        ("r", "commit"), ("w", read), ("w", "rollback"), ("w", "reset role")]
    yield "open/revoke_beside_migration", [("s", "grant select on iso_a to iso_reader"), ("w", "set role iso_reader"),
        ("r", "begin"), ("r", "create table iso_new(k int)"), ("w", read),
        ("s", "revoke select on iso_a from iso_reader"), ("w", read), ("r", "commit"), ("w", "reset role"),
        ("s", "drop table iso_new")]
    definer = "create or replace function iso_new_f() returns int language sql security definer as 'select {}'"
    yield "open/replace_definer", [("s", definer.format(1)), ("w", "begin"), ("w", "select iso_new_f() from iso_a"),
        ("r", "begin"), ("r", definer.format(2)), ("w", "select iso_new_f() from iso_a"), ("r", "commit"),
        ("w", "select iso_new_f() from iso_a"), ("w", "commit"), ("s", "drop function iso_new_f()")]
    yield "open/writer_beside_grant", [("w", "begin"), ("w", "update iso_a set v=v+1"),
        ("s", "grant select on iso_a to iso_reader"), ("s", "comment on table iso_a is 's'"), ("w", "commit"),
        ("s", "select v, obj_description('iso_a'::regclass) from iso_a"),
        ("s", "revoke select on iso_a from iso_reader; comment on table iso_a is null")]
    yield "open/savepoint", [("r", "begin"), ("r", "savepoint x"), ("r", "grant select on iso_a to iso_reader"),
        ("r", f.format(1)), ("r", "rollback to x"), ("s", f.format(2)), ("r", "select iso_new_f(1)"),
        ("r", "commit"), ("s", "select has_table_privilege('iso_reader','iso_a','select')"),
        ("s", "drop function iso_new_f(int)")]


def two_databases():
    """An open schema change in one database, and what goes on in another (session x) and beside it."""
    small = "update iso_small set v=v+1 where k=1 returning v"
    changes = {
        "type": ("create type iso_mood as enum('a')", "alter type iso_mood add value 'b'", "select enum_range(null::iso_mood)", "drop type iso_mood"),
        "extension": ("select 1", "create extension hstore", "select 'a=>1'::hstore -> 'a'", "drop extension hstore"),
        "view": ("create view iso_new as select 1 as one", "drop view iso_new", "select to_regclass('iso_new')", "select 1"),
        "schema": ("create schema iso_s; create table iso_s.t(i serial)", "drop schema iso_s cascade", "select to_regclass('iso_s.t')", "select 1"),
        "sequence": ("create sequence iso_new", "alter sequence iso_new restart 41", "select nextval('iso_new')", "drop sequence iso_new"),
        "table": ("create table iso_new(i int)", "alter table iso_new add j int", "select count(i),count(j) from iso_new", "drop table iso_new"),
        "routine": ("create table iso_new(i int)", "do $$ begin drop table iso_new; create table iso_new(t text); end $$",
                    "select count(t) from iso_new", "drop table iso_new"),
        "reindex": ("create table iso_new(i int primary key); insert into iso_new values(1)", "reindex table iso_new",
                    "select i from iso_new where i=1", "drop table iso_new"),
    }
    for name, (before, change, seen, after) in changes.items():
        for end in ("commit", "rollback"):
            undo = after if end == "commit" or name not in ("view", "schema", "extension") else {
                "view": "drop view iso_new", "schema": "drop schema iso_s cascade", "extension": "select 1"}[name]
            look = seen if end == "commit" or name not in ("type", "extension") else "select 1"
            yield f"apart/{name}/{end}", [("s", "set client_min_messages=error"), ("s", before), ("r", "set client_min_messages=error"),
                ("r", "begin"), ("r", change), ("x", small), ("x", "begin"), ("x", "create table iso_new(k int)"), ("x", small),
                ("x", "commit"), ("x", "select count(*) from iso_new"), ("r", end), ("x", small), ("s", look), ("s", undo)]
    kind = "create type iso_mood as enum('a','b')"
    # Both have one open, and end in either order.
    for first, second in (("r", "x"), ("x", "r")):
        yield f"apart/both/{first}", [("r", "begin"), ("x", "begin"), ("r", kind), ("x", kind), ("x", "alter type iso_mood add value 'c'"),
            ("r", "create table iso_new(m iso_mood)"), ("x", "create table iso_new(m iso_mood)"), ("r", "insert into iso_new values('a')"),
            ("x", "insert into iso_new values('b')"), (first, "commit"), (second, "select m from iso_new"), (second, "commit"),
            ("s", "select m, enum_range(null::iso_mood) from iso_new"), ("x", "select m, enum_range(null::iso_mood) from iso_new"),
            ("s", "drop table iso_new; drop type iso_mood")]
    # What is undone inside the transaction, with writes before and after.
    yield "apart/savepoint", [("s", "create type iso_mood as enum('a')"), ("r", "begin"), ("r", "update iso_a set v=v+1 where k=1"),
        ("r", "savepoint one"), ("r", "alter type iso_mood rename to iso_moods"), ("r", "insert into iso_b values(2,2)"), ("x", small),
        ("r", "rollback to one"), ("r", "select 'a'::iso_mood"), ("r", "alter type iso_mood add value 'z'"), ("r", "insert into iso_c values(2,2)"),
        ("x", small), ("r", "commit"), ("s", "select (select count(*) from iso_b),(select count(*) from iso_c),(select v from iso_a),enum_range(null::iso_mood)"),
        ("s", "drop type iso_mood")]
    yield "apart/error", [("r", "begin"), ("r", kind), ("r", "select 1/0"), ("x", small), ("r", "commit"), ("s", "select to_regtype('iso_mood')")]
    # A wait for a lock beside an open change ends as it does elsewhere.
    yield "apart/timeout", [("r", "begin"), ("r", kind), ("r", "alter table iso_a add j int"), ("s", "set lock_timeout='100ms'"),
        ("s", "select j from iso_a"), ("x", small), ("r", "rollback"), ("s", "select k from iso_a")]
    yield "apart/deadlock", [("r", "set deadlock_timeout='10s'"), ("s", "set deadlock_timeout='100ms'"), ("r", "begin"), ("s", "begin"),
        ("r", "alter table iso_c add j int"), ("s", "alter table iso_b add j int"), ("x", small), ("r", "@wait alter table iso_b add j int"),
        ("s", "alter table iso_c add j int"), ("r", "@drain"), ("x", small), ("s", "rollback"), ("r", "rollback"), ("x", small)]
    # Rows keep their transaction, whoever has read them before.
    stamps = "select k,v,xmin::text::int=(select v from iso_box_x) from iso_new order by k"
    yield "apart/vacuum_full", [("s", "create table iso_new(k int primary key, v int); insert into iso_new select i,i from generate_series(1,5) i; "
         "delete from iso_new where k in (1,4); create table iso_box_x(v int); insert into iso_box_x select xmin::text::int from iso_new limit 1"),
        ("r", RR), ("r", "select count(*) from iso_a"), ("s", "vacuum full iso_new"), ("s", stamps), ("s", "update iso_new set v=v+1 where k=2 returning v"),
        ("s", "insert into iso_new values(1,1) returning v"), ("s", "insert into iso_new values(2,1)"), ("r", "commit"), ("r", stamps),
        ("s", "drop table iso_new, iso_box_x")]


def open_alterations():
    """Changes of a table that others use too: only those who need that table wait."""
    row = "select k,v from iso_a order by k"
    write_b = "update iso_b set v=v+1 where k=1"
    fix_b = "update iso_b set v=v-1 where k=1"
    bump = "create trigger iso_new_t before update on iso_a for each row execute function iso_bump()"
    fresh = "drop table if exists iso_new; create table iso_new(k int primary key, v int); insert into iso_new values(1,10),(2,20)"
    gone = "drop table if exists iso_new, iso_new2"
    quiet = "set client_min_messages=error"
    # What changes, whether readers wait too, and what a reader and a writer then get.
    changes = {
        "add": "alter table iso_new add column w int default 7",
        "add_volatile": "alter table iso_new add column w float default random() * 0 + 7",
        "drop_column": "alter table iso_new drop column v",
        "rename_column": "alter table iso_new rename column v to w",
        "type": "alter table iso_new alter column v type text using v || '!'",
        "default": "alter table iso_new alter column v set default 5",
        "not_null": "alter table iso_new alter column v set not null",
        "check": "alter table iso_new add constraint big check (v > 5)",
        "unique": "alter table iso_new add constraint one unique (v)",
        "drop_key": "alter table iso_new drop constraint iso_new_pkey",
        "rename": "alter table iso_new rename to iso_new2",
        "drop": "drop table iso_new",
        "truncate": "truncate iso_new",
        "index": "create index iso_new_i on iso_new(v)",
        "unique_index": "create unique index iso_new_i on iso_new(v)",
        "trigger": "create trigger iso_new_t before update on iso_new for each row execute function iso_bump()",
        "security": "alter table iso_new enable row level security",
        "rule": "create rule iso_new_r as on insert to iso_new do instead nothing",
    }
    read = "select * from iso_new order by 1"
    writes = {"insert": "insert into iso_new values(3,30)", "update": "update iso_new set k=k+10 where k=1 returning *"}
    for name, change in changes.items():
        for decision in ("commit", "rollback"):
            weak = name in ("index", "unique_index", "trigger")
            for kind, write in writes.items():
                # Both waiters go on at the same moment, so the reader looks at the row
                # that the writer leaves alone.
                waits = [("s", read if weak else "@wait select * from iso_new where k=2")]
                yield f"alter/{name}/{decision}/{kind}", [("s", quiet), ("s", fresh), ("w", "begin"), ("w", change),
                    ("r", write_b), ("r", row)] + waits + [("r", "@wait " + write), ("w", decision)] + (
                    [] if weak else [("s", "@drain")]) + [("r", "@drain"), ("s", read), ("r", fix_b), ("s", gone)]
    # The change itself waits for those who use the table.
    for name in ("add", "drop", "truncate", "index", "trigger"):
        yield f"alter/after_writer/{name}", [("s", quiet), ("s", fresh), ("r", "begin"), ("r", writes["update"]),
            ("w", "@wait " + changes[name]), ("s", write_b), ("s", fix_b), ("r", "commit"), ("w", "@drain"), ("s", read), ("s", gone)]
        yield f"alter/after_reader/{name}", [("s", quiet), ("s", fresh), ("r", "begin"), ("r", read)] + (
            [("w", changes[name])] if name in ("index", "trigger") else [("w", "@wait " + changes[name]), ("s", write_b), ("s", fix_b)]) + [
            ("r", "commit")] + ([] if name in ("index", "trigger") else [("w", "@drain")]) + [("s", read), ("s", gone)]
    # The writer's rows are part of what is rewritten, checked and indexed.
    yield "alter/new_rows/unique", [("s", quiet), ("s", fresh), ("r", "begin"), ("r", "insert into iso_new values(3,20)"),
        ("w", "@wait " + changes["unique"]), ("r", "commit"), ("w", "@drain"), ("s", gone)]
    yield "alter/new_rows/check", [("s", quiet), ("s", fresh), ("r", "begin"), ("r", "insert into iso_new values(3,1)"),
        ("w", "@wait " + changes["check"]), ("r", "commit"), ("w", "@drain"), ("s", gone)]
    yield "alter/new_rows/type", [("s", quiet), ("s", fresh), ("r", "begin"), ("r", "insert into iso_new values(3,1)"),
        ("w", "@wait " + changes["type"]), ("r", "commit"), ("w", "@drain"), ("s", read), ("s", gone)]
    # Two migrations.
    for decision in ("commit", "rollback"):
        yield "alter/other_tables/" + decision, [("s", quiet), ("s", fresh), ("s", "create table iso_new2(k int)"),
            ("w", "begin"), ("r", "begin"), ("w", changes["add"]), ("r", "alter table iso_new2 add column w int"),
            ("w", "insert into iso_new values(3,30,300)"), ("r", "insert into iso_new2 values(1,2)"), ("s", write_b), ("s", fix_b),
            ("r", decision), ("w", decision), ("s", read), ("s", "select * from iso_new2"), ("s", gone)]
        for first, second in (("add", "add"), ("add", "rename_column"), ("drop", "add"), ("drop", "drop"), ("truncate", "drop"),
                              ("index", "index"), ("rename", "add"), ("index", "add"), ("trigger", "drop")):
            yield f"alter/same_table/{first}_{second}/{decision}", [("s", quiet), ("s", fresh), ("w", "begin"), ("w", changes[first]),
                ("r", "@wait " + changes[second]), ("s", write_b), ("s", fix_b), ("w", decision), ("r", "@drain"), ("s", read), ("s", gone)]
    # What refers to a table keeps it as it is.
    view = "create view iso_new_v as select k,v from iso_new"
    for name in ("drop", "drop_column", "rename_column", "rename", "type"):
        yield f"alter/view_before/{name}", [("s", quiet), ("s", fresh), ("r", "begin"), ("r", view), ("w", "@wait " + changes[name]),
            ("r", "commit"), ("w", "@drain"), ("s", "drop view iso_new_v"), ("s", gone)]
        yield f"alter/view_after/{name}", [("s", quiet), ("s", fresh), ("w", "begin"), ("w", changes[name]), ("r", "@wait " + view),
            ("w", "commit"), ("r", "@drain"), ("s", "drop view if exists iso_new_v"), ("s", gone)]
    child = "create table iso_new2(k int references iso_new)"
    yield "alter/foreign_key/before_drop", [("s", quiet), ("s", fresh), ("r", "begin"), ("r", child), ("s", read),
        ("w", "@wait " + changes["drop"]), ("r", "commit"), ("w", "@drain"), ("s", gone)]
    yield "alter/foreign_key/after_drop", [("s", quiet), ("s", fresh), ("w", "begin"), ("w", changes["drop"]), ("r", "@wait " + child),
        ("w", "commit"), ("r", "@drain"), ("s", gone)]
    yield "alter/foreign_key/parent_writer", [("s", quiet), ("s", fresh), ("w", "begin"), ("w", child), ("w", "insert into iso_new2 values(1)"),
        ("s", read), ("r", "@wait delete from iso_new where k=1"), ("w", "commit"), ("r", "@drain"), ("s", gone)]
    yield "alter/foreign_key/add", [("s", quiet), ("s", fresh), ("s", "create table iso_new2(k int); insert into iso_new2 values(1)"),
        ("r", "begin"), ("r", "delete from iso_new where k=1"), ("w", "@wait alter table iso_new2 add foreign key (k) references iso_new"),
        ("r", "commit"), ("w", "@drain"), ("s", gone)]
    # The same with many rows, which one query tests.
    many = ("create table iso_new(k int primary key, v int, note text); insert into iso_new select g, g, 'x' from generate_series(1,900) g; "
        "create table iso_new2(k int); insert into iso_new2 select g % 800 + 1 from generate_series(1,2400) g")
    rules = {"foreign_key": ("alter table iso_new2 add foreign key (k) references iso_new", "delete from iso_new where k={}"),
        "null": ("alter table iso_new alter v set not null", "update iso_new set v=null where k={0} and k<801"),
        "check": ("alter table iso_new add check (v<1000 or k>800)", "update iso_new set v=v+1000 where k={}")}
    for name, (rule, breaks) in rules.items():
        for end in ("commit", "rollback"):
            yield f"alter/many/{name}/after_{end}", [("s", quiet), ("s", many), ("r", "begin"), ("r", breaks.format(700)), ("w", "@wait " + rule),
                ("r", end), ("w", "@drain"), ("s", gone)]
        yield f"alter/many/{name}/harmless", [("s", quiet), ("s", many), ("r", "begin"), ("r", breaks.format(850)), ("w", "@wait " + rule),
            ("r", "commit"), ("w", "@drain"), ("s", gone)]
        yield f"alter/many/{name}/before", [("s", quiet), ("s", many), ("w", "begin"), ("w", rule), ("r", "@wait " + breaks.format(700)),
            ("w", "commit"), ("r", "@drain"), ("s", gone)]
    yield "alter/many/validate", [("s", quiet), ("s", many), ("s", rules["foreign_key"][0] + " not valid"), ("r", "begin"),
        ("r", "select count(*) from iso_new"), ("w", "delete from iso_new where k=850"), ("w", "alter table iso_new2 validate constraint iso_new2_k_fkey"),
        ("r", "commit"), ("r", rules["foreign_key"][1].format(700)), ("s", gone)]
    # A savepoint gives up its lock.
    for name in ("add", "drop", "truncate", "index"):
        yield f"alter/savepoint/{name}", [("s", quiet), ("s", fresh), ("w", "begin"), ("w", "savepoint x"), ("w", changes[name]),
            ("w", "rollback to x"), ("s", writes["update"]), ("r", writes["insert"]), ("w", read), ("w", changes[name]),
            ("w", "commit"), ("s", read), ("s", gone)]
    # A kept snapshot.
    for name in ("add", "drop_column", "drop", "truncate", "index", "trigger"):
        yield f"alter/repeatable/elsewhere/{name}", [("s", quiet), ("s", fresh), ("r", RR), ("r", row), ("w", changes[name]),
            ("r", write_b), ("r", row), ("r", "commit"), ("r", fix_b), ("s", gone)]
    # Prepared statements and procedures follow the change.
    yield "alter/prepared", [("s", quiet), ("s", fresh), ("r", "prepare iso_p as select v from iso_new where k=1"), ("r", "execute iso_p"),
        ("w", "begin"), ("w", "alter table iso_new drop column k, add column k int default 1"), ("r", "@wait execute iso_p"),
        ("w", "commit"), ("r", "@drain"), ("r", "deallocate iso_p"), ("s", gone)]
    yield "alter/procedure", [("s", quiet), ("s", fresh),
        ("s", "create function iso_new_f() returns int language plpgsql as $$ begin update iso_new set v=v+1; return (select sum(v) from iso_new); end $$"),
        ("w", "begin"), ("w", "alter table iso_new alter column v type numeric"), ("r", "@wait select iso_new_f()"), ("s", row),
        ("w", "commit"), ("r", "@drain"), ("s", "drop function iso_new_f()"), ("s", gone)]
    # COPY starts over on the new definition.
    for name in ("add", "drop_column", "type", "default", "truncate"):
        yield f"alter/copy/{name}", [("s", quiet), ("s", fresh), ("w", "begin"), ("w", changes[name]),
            ("r", "@wait @copy copy iso_new(k) from stdin\n7\n8\n"), ("s", write_b), ("s", fix_b), ("w", "commit"),
            ("r", "@drain"), ("s", read), ("s", gone)]
    # Who may not change a table doesn't stop others either.
    yield "alter/not_owner", [("s", quiet), ("s", fresh), ("w", "set role iso_reader"), ("w", "begin"), ("w", changes["drop"]),
        ("s", writes["update"]), ("w", "rollback"), ("w", "begin"), ("w", changes["add"]), ("s", read), ("w", "rollback"),
        ("w", "reset role"), ("s", gone)]
    yield "alter/lock_timeout", [("s", quiet), ("s", fresh), ("w", "begin"), ("w", changes["add"]), ("r", "set lock_timeout='50ms'"),
        ("r", read), ("r", changes["drop"]), ("r", "begin"), ("r", "lock table iso_new in access share mode nowait"), ("r", "rollback"), ("r", write_b), ("r", fix_b),
        ("r", "reset lock_timeout"), ("w", "commit"), ("r", read), ("s", gone)]
    yield "alter/deadlock", [("s", quiet), ("s", fresh), ("s", "create table iso_new2(k int)"), ("r", "set deadlock_timeout='10s'"),
        ("w", "set deadlock_timeout='100ms'"), ("w", "begin"), ("r", "begin"), ("w", changes["add"]),
        ("r", "alter table iso_new2 add column w int"), ("r", "@wait select * from iso_new"), ("w", "select * from iso_new2"),
        ("w", "rollback"), ("r", "@drain"), ("r", "commit"), ("s", gone), ("r", "reset deadlock_timeout"), ("w", "reset deadlock_timeout")]


def open_partitions():
    """Partitions come and go: only those wait who need that partition or the table above it."""
    quiet = "set client_min_messages=error"
    write_b, fix_b = "update iso_b set v=v+1 where k=1", "update iso_b set v=v-1 where k=1"
    fresh = ("create table iso_new(k int primary key, v int) partition by range (k); "
             "create table iso_new_a partition of iso_new for values from (0) to (10); "
             "create table iso_new_b partition of iso_new for values from (10) to (20); "
             "insert into iso_new values(1,10),(11,110)")
    default = "create table iso_new_d partition of iso_new default; insert into iso_new values(100,1)"
    other = "create table iso_new2(k int primary key, v int); insert into iso_new2 values(21,210)"
    gone = "drop table if exists iso_new, iso_new2, iso_new3 cascade; drop table if exists iso_new_b"
    changes = {
        "create": "create table iso_new2 partition of iso_new for values from (20) to (30)",
        "attach": "alter table iso_new attach partition iso_new2 for values from (20) to (30)",
        "detach": "alter table iso_new detach partition iso_new_b",
        "drop": "drop table iso_new_b",
    }
    read = "select tableoid::regclass, k, v from iso_new order by 2"
    parts = "select inhrelid::regclass::text from pg_inherits where inhparent='iso_new'::regclass order by 1"
    writes = {
        "old": "insert into iso_new values(2,20)", "new": "insert into iso_new values(25,250)",
        "gone": "insert into iso_new values(12,120)", "update": "update iso_new set v=v+1 where k=11 returning *",
        "move": "update iso_new set k=k+11 where k=1 returning *", "leaf": "insert into iso_new_a values(3,30)",
    }
    def start(name, more=()):
        yield from [("s", quiet), ("s", gone), ("s", fresh)] + [("s", x) for x in more] + ([("s", other)] if name == "attach" else [])
        # PostgreSQL looks up a partition's bounds above it once.
        yield "r", "insert into iso_new_a values(9,90)"
    for name, change in changes.items():
        for decision in ("commit", "rollback"):
            for kind, write in writes.items():
                # ATTACH lets those go on who don't need the new partition.
                free = kind == "leaf" or name == "attach"
                yield f"partition/{name}/{decision}/{kind}", [*start(name), ("w", "begin"), ("w", change), ("s", write_b),
                    ("r", write if free else "@wait " + write), ("s", fix_b), ("w", decision)] + (
                    [] if free else [("r", "@drain")]) + [("s", read), ("s", parts), ("s", gone)]
            yield f"partition/{name}/{decision}/read", [*start(name), ("w", "begin"), ("w", change), ("s", write_b),
                ("r", read if name == "attach" else "@wait " + read), ("s", fix_b), ("w", decision)] + (
                [] if name == "attach" else [("r", "@drain")]) + [("s", read), ("s", gone)]
        # The writer was first: its row has to be where it belongs.
        for end in ("commit", "rollback"):
            write = {"create": "new", "attach": "new", "detach": "gone", "drop": "gone"}[name]
            for how, more in (("default", [default]), ("plain", [])):
                if not more and write == "new":
                    continue
                yield f"partition/{name}/after_writer/{how}/{end}", [*start(name, more), ("r", "begin"), ("r", writes[write]),
                    ("w", "@wait " + change), ("s", write_b), ("s", fix_b), ("r", end), ("w", "@drain"), ("s", read), ("s", parts), ("s", gone)]
        yield f"partition/{name}/after_reader", [*start(name), ("r", "begin"), ("r", read),
            ("w", change if name == "attach" else "@wait " + change), ("s", write_b), ("s", fix_b), ("r", "commit")] + (
            [] if name == "attach" else [("w", "@drain")]) + [("s", read), ("s", gone)]
        yield f"partition/{name}/savepoint", [*start(name), ("w", "begin"), ("w", "savepoint x"), ("w", change),
            ("w", "rollback to x"), ("r", writes["gone"]), ("s", read), ("w", change), ("w", "commit"), ("s", read), ("s", gone)]
        yield f"partition/{name}/own_rows", [*start(name), ("w", "begin"), ("w", writes["old"]), ("w", change),
            ("w", writes["new"] if name in ("create", "attach") else read), ("s", write_b), ("w", read), ("w", "commit"), ("s", read), ("s", fix_b), ("s", gone)]
        yield f"partition/{name}/lock_timeout", [*start(name), ("r", "begin"), ("r", writes["gone"]), ("w", "set lock_timeout='50ms'"),
            ("w", change), ("w", "reset lock_timeout"), ("r", "commit"), ("s", parts), ("s", gone)]
    # Two changes of the same table: the second goes on from the first.
    third = {"create": "create table iso_new3 partition of iso_new for values from ({}) to ({})", "detach": changes["detach"], "drop": changes["drop"],
             "attach": "alter table iso_new attach partition iso_new3 for values from ({}) to ({})"}
    for decision in ("commit", "rollback"):
        for first in changes:
            for second, text in third.items():
                for at in (("apart", 30, 40), ("same", 25, 40)) if "{" in text else (("", 0, 0),):
                    more = ["create table iso_new3(k int primary key, v int)"] if second == "attach" else []
                    yield f"partition/two/{first}_{second}{at[0]}/{decision}", [*start(first, more), ("w", "begin"), ("w", changes[first]),
                        ("r", "@wait " + text.format(*at[1:])), ("s", write_b), ("s", fix_b), ("w", decision), ("r", "@drain"),
                        ("s", parts), ("s", read), ("s", gone)]
    # Rows in the default partition that the new one would take.
    for name in ("create", "attach"):
        yield f"partition/{name}/taken", [*start(name, [default, writes["new"]]), ("w", "begin"), ("w", change := changes[name]), ("s", write_b),
            ("w", "rollback"), ("r", "delete from iso_new where k=25"), ("w", change), ("s", read), ("s", fix_b), ("s", gone)]
        # Others of the default partition's rows wait.
        yield f"partition/{name}/default_row", [*start(name, [default]), ("w", "begin"), ("w", changes[name]), ("s", write_b),
            ("r", "@wait update iso_new_d set v=v+1 returning *"), ("w", "commit"), ("r", "@drain"), ("s", read), ("s", fix_b), ("s", gone)]
    # A partitioned table in between: only what goes there waits.
    deep = ("create table iso_new_c partition of iso_new for values from (30) to (90) partition by range (k); "
            "create table iso_new_c1 partition of iso_new_c for values from (30) to (40); insert into iso_new values(31,310)")
    low = "create table iso_new2 partition of iso_new_c for values from (40) to (50)"
    yield "partition/deep/beside", [*start("", [deep]), ("w", "begin"), ("w", low), ("r", writes["old"]), ("s", "@wait insert into iso_new values(32,320)"),
        ("w", "commit"), ("s", "@drain"), ("s", read), ("s", gone)]
    yield "partition/deep/new", [*start("", [deep]), ("w", "begin"), ("w", low), ("r", "@wait insert into iso_new values(42,420)"), ("s", write_b),
        ("w", "commit"), ("r", "@drain"), ("s", read), ("s", fix_b), ("s", gone)]
    yield "partition/deep/rollback", [*start("", [deep]), ("w", "begin"), ("w", low), ("r", "@wait insert into iso_new values(42,420)"), ("s", write_b),
        ("w", "rollback"), ("r", "@drain"), ("s", read), ("s", fix_b), ("s", gone)]
    # Foreign keys from and to the table.
    refer = "alter table iso_new add foreign key (v) references iso_new3"
    keys = "create table iso_new3(k int primary key); insert into iso_new3 select g from generate_series(10,250) g"
    for name in ("create", "attach"):
        yield f"partition/{name}/foreign_key", [*start(name, [keys, refer]), ("w", "begin"), ("w", changes[name]), ("w", "insert into iso_new values(22,210)"),
            ("s", write_b), ("r", "@wait delete from iso_new3 where k=210"), ("w", "commit"), ("r", "@drain"), ("s", read), ("s", fix_b), ("s", gone)]
    yield "partition/attach/foreign_key_missing", [*start("attach", [keys, refer]), ("r", "begin"), ("r", "delete from iso_new3 where k=210"),
        ("w", "@wait " + changes["attach"]), ("r", "commit"), ("w", "@drain"), ("s", parts), ("s", gone)]
    referring = "create table iso_new3(k int references iso_new); insert into iso_new3 values(1)"
    for name in ("detach", "drop"):
        yield f"partition/{name}/referred", [*start(name, [referring]), ("r", "begin"), ("r", "insert into iso_new3 values(11)"),
            ("w", "@wait " + changes[name]), ("s", write_b), ("r", "commit"), ("w", "@drain"), ("s", parts), ("s", fix_b), ("s", gone)]
    yield "partition/detach/referring", [*start("detach", [referring]), ("w", "begin"), ("w", changes["detach"]), ("s", write_b),
        ("r", "@wait insert into iso_new3 values(11)"), ("w", "commit"), ("r", "@drain"), ("s", "select * from iso_new3 order by 1"), ("s", fix_b), ("s", gone)]
    # Prepared statements and procedures find the new partition.
    yield "partition/prepared", [*start("create"), ("r", "prepare iso_p(int) as insert into iso_new values($1,0)"), ("r", "execute iso_p(3)"),
        ("w", "begin"), ("w", changes["create"]), ("r", "@wait execute iso_p(26)"), ("w", "commit"), ("r", "@drain"), ("s", read), ("r", "deallocate iso_p"), ("s", gone)]
    yield "partition/copy", [*start("create"), ("w", "begin"), ("w", changes["create"]), ("r", "@wait @copy copy iso_new from stdin\n7\t1\n27\t2\n"),
        ("s", write_b), ("w", "commit"), ("r", "@drain"), ("s", read), ("s", fix_b), ("s", gone)]


def open_indexes():
    """An index that is built or dropped CONCURRENTLY waits for those who write its table, and keeps nobody else waiting."""
    quiet, gone = "set client_min_messages=error", "drop table if exists iso_new, iso_new2 cascade"
    fresh = "create table iso_new(k int, v int); insert into iso_new values(1,10),(2,20); create index iso_new_old on iso_new(k)"
    start = [("s", quiet), ("s", gone), ("s", fresh)]
    write_b, fix_b = "update iso_b set v=v+1 where k=1", "update iso_b set v=v-1 where k=1"
    shown = ("select c.relname, i.indisunique, i.indisvalid from pg_index i join pg_class c on c.oid=i.indexrelid "
             "join pg_class t on t.oid=i.indrelid where t.relname='iso_new' order by 1")
    read = "select * from iso_new where v>0 order by k, v"
    create, unique = "create index concurrently iso_new_i on iso_new(v)", "create unique index concurrently iso_new_i on iso_new(v)"
    drop = "drop index concurrently iso_new_old"
    for name, change in (("create", create), ("unique", unique), ("drop", drop)):
        for end in ("commit", "rollback"):
            for what, write in (("insert", "insert into iso_new values(3,20)"), ("update", "update iso_new set v=20 where k=1"),
                                ("delete", "delete from iso_new where k=2")):
                yield f"indexes/{name}/{what}/{end}", [*start, ("r", "begin"), ("r", write), ("w", "@wait " + change), ("s", write_b), ("s", fix_b),
                    ("r", end), ("w", "@drain"), ("s", shown), ("s", read), ("s", "insert into iso_new values(4,10)"), ("s", read), ("s", gone)]
            yield f"indexes/{name}/table/{end}", [*start, ("r", "begin"), ("r", "drop table iso_new"), ("w", "@wait " + change), ("s", write_b), ("s", fix_b),
                ("r", end), ("w", "@drain"), ("s", shown), ("s", gone)]
        yield f"indexes/{name}/block", [*start, ("w", "begin"), ("w", change), ("w", "rollback"), ("s", shown), ("s", gone)]
        yield f"indexes/{name}/twice", [*start, ("w", change), ("w", change), ("s", shown), ("s", gone)]
        yield f"indexes/{name}/lock_timeout", [*start, ("r", "begin"), ("r", "insert into iso_new values(3,30)"), ("w", "set lock_timeout='50ms'"),
            ("w", change), ("w", "reset lock_timeout"), ("r", "commit"), ("s", read), ("s", gone)]


def open_callers():
    """A query calls a function that writes, once for each row. The query keeps its view, the function reads the newest one."""
    quiet = "set client_min_messages=error"
    gone = ("drop table if exists iso_new, iso_new2, iso_new3 cascade; drop function if exists iso_call(int), iso_key(int), iso_up(int), "
            "iso_try(int), iso_deep(int), iso_still(int)")
    # It stops at the second row as long as somebody has the lock.
    fresh = ("create table iso_new(k int primary key, v int); insert into iso_new values(1,10),(2,20),(3,30); "
             "create table iso_new2(k int, c int, s int); create table iso_new3(k int primary key, v int); "
             "create function iso_call(n int) returns int language plpgsql as $$ begin if n%10=2 then perform pg_advisory_xact_lock(77); end if; "
             "insert into iso_new2 values(n, (select count(*) from iso_new), (select sum(v) from iso_new)); return (select count(*) from iso_new2); end $$; "
             "create function iso_key(n int) returns int language plpgsql as $$ begin insert into iso_new3 values(n,n); return n; end $$; "
             "create function iso_up(n int) returns int language plpgsql as $$ begin update iso_new set v=v+1 where k=n; return (select v from iso_new where k=n); end $$; "
             "create function iso_try(n int) returns int language plpgsql as $$ begin insert into iso_new2 values(n,0,0); begin perform iso_up(n); "
             "insert into iso_new3 values(n,n); exception when unique_violation then return -n; end; return n; end $$; "
             "create function iso_deep(n int) returns int language plpgsql as $$ begin return (select sum(iso_call(k+n*10)) from iso_new); end $$; "
             "create function iso_still(n int) returns int language plpgsql stable as $$ begin return (select count(iso_call(k+n*10)) from iso_new)*100+(select count(*) from iso_new2); end $$")
    start = [("s", quiet), ("s", gone), ("s", fresh)]
    rows, calls, keys = "select * from iso_new order by k", "select * from iso_new2 order by k, c, s", "select * from iso_new3 order by k"
    write_b, fix_b = "update iso_b set v=v+1 where k=1", "update iso_b set v=v-1 where k=1"
    held = [("r", "begin"), ("r", "select pg_advisory_xact_lock(77)")]
    queries = {
        "target": "select k, v, iso_call(k), (select sum(v) from iso_new) from iso_new order by k",
        "correlated": "select k, iso_call(k), (select v from iso_new x where x.k=t.k) from iso_new t order by k",
        "filter": "select k, v from iso_new where iso_call(k)>0 order by k",
        "sum": "select count(iso_call(k)), sum(v) from iso_new",
        "cte": "with x as (select k, iso_call(k) as c from iso_new) select count(c), (select sum(v) from iso_new) from x",
        "source": "select t.k, t.v, c from iso_new t, lateral iso_call(t.k) c order by 1",
        "insert": "insert into iso_new3 select k, iso_call(k) from iso_new order by k",
        "values": "insert into iso_new3 values(1,iso_call(1)),(2,iso_call(2)),(3,(select count(*) from iso_new)) returning *",
        "deep": "select k, v, iso_deep(k) from iso_new order by k",
        "still": "select k, v, iso_still(k) from iso_new order by k",
    }
    for level, begin in (("rc", "begin"), ("rr", "begin isolation level repeatable read")):
        for name, query in queries.items():
            for end in ("commit", "rollback"):
                yield f"callers/{level}/{name}/{end}/beside", [*start, ("w", begin), ("w", query), ("s", write_b), ("r", "insert into iso_new values(4,40)"),
                    ("r", calls), ("w", calls), ("w", rows), ("w", end), ("s", calls), ("s", keys), ("s", fix_b), ("s", gone)]
            # Others commit while the query is at its second row.
            yield f"callers/{level}/{name}/between", [*start, *held, ("w", begin), ("w", "@wait " + query), ("s", "insert into iso_new values(4,40)"),
                ("s", "update iso_new set v=v+100 where k<>2"), ("r", "commit"), ("w", "@drain"), ("w", rows), ("w", "commit"), ("s", calls), ("s", keys), ("s", gone)]
            yield f"callers/{level}/{name}/undone", [*start, ("w", begin), ("w", "insert into iso_new values(5,50)"), ("w", "savepoint x"), ("w", query),
                ("w", "rollback to x"), ("w", calls), ("s", write_b), ("w", query), ("w", "commit"), ("s", calls), ("s", keys), ("s", rows), ("s", fix_b), ("s", gone)]
        for end in ("commit", "rollback"):
            # A key that somebody else has just added, and a row that he changes.
            yield f"callers/{level}/key/{end}", [*start, ("r", "begin"), ("r", "insert into iso_new3 values(2,0)"), ("w", begin),
                ("w", "@wait select iso_key(k) from iso_new order by k"), ("s", write_b), ("r", end), ("w", "@drain"), ("w", "commit"), ("s", keys), ("s", fix_b), ("s", gone)]
            for name, query in {"target": "select k, v, iso_up(k) from iso_new order by k", "filter": "select k, v from iso_new where iso_up(k)>0 order by k",
                                "insert": "insert into iso_new3 select k, iso_up(k) from iso_new order by k"}.items():
                yield f"callers/{level}/row/{name}/{end}", [*start, ("r", "begin"), ("r", "update iso_new set v=v+100 where k=2"), ("w", begin),
                    ("w", "@wait " + query), ("s", write_b), ("r", end), ("w", "@drain"), ("w", rows), ("w", "commit"), ("s", rows), ("s", keys), ("s", fix_b), ("s", gone)]
            # An error that the function catches takes back only what it did since.
            yield f"callers/{level}/caught/{end}", [*start, ("r", "begin"), ("r", "insert into iso_new3 values(2,0)"), ("w", begin),
                ("w", "@wait select k, v, iso_try(k) from iso_new order by k"), ("r", end), ("w", "@drain"), ("w", rows), ("w", "commit"), ("s", rows), ("s", calls),
                ("s", keys), ("s", gone)]
        yield f"callers/{level}/twice", [*start, ("w", begin), ("w", "select iso_up(k) from iso_new order by k"),
            ("r", "@wait select k, v, iso_up(k) from iso_new order by k"), ("s", write_b), ("w", "commit"), ("r", "@drain"), ("s", rows), ("s", fix_b), ("s", gone)]
    # The table that the function writes gets another shape meanwhile. A kept snapshot can't write there any more (docs/locks.md).
    for end in ("commit", "rollback"):
        yield f"callers/reshaped/{end}", [*start, ("r", "begin"), ("r", "alter table iso_new3 add column x int default 7"), ("w", "begin"),
            ("w", "@wait select iso_key(k) from iso_new order by k"), ("s", write_b), ("r", end), ("w", "@drain"), ("w", "commit"), ("s", keys), ("s", fix_b), ("s", gone)]


def open_refreshes():
    """REFRESH keeps those waiting who want the materialized view, or with CONCURRENTLY only those who change it."""
    quiet = "set client_min_messages=error"
    write_b, fix_b = "update iso_b set v=v+1 where k=1", "update iso_b set v=v-1 where k=1"
    gone = "drop table if exists iso_new, iso_new2, iso_new3 cascade"
    fresh = ("create table iso_new(k int primary key, v int); insert into iso_new values(1,10),(2,20); "
             "create materialized view iso_new_m as select k, v from iso_new; create unique index on iso_new_m(k); "
             "insert into iso_new values(3,30); update iso_new set v=11 where k=1")
    read, add = "select * from iso_new_m order by k", "insert into iso_new values(4,40)"
    kept = "select relispopulated from pg_class where relname='iso_new_m'"
    refreshes = {"plain": "refresh materialized view iso_new_m", "concurrently": "refresh materialized view concurrently iso_new_m"}
    start = [("s", quiet), ("s", gone), ("s", fresh)]
    for name, refresh in refreshes.items():
        plain = name == "plain"
        for end in ("commit", "rollback"):
            # Everybody else goes on, those who write the table below it too.
            yield f"refresh/{name}/{end}/beside", [*start, ("w", "begin"), ("w", refresh), ("s", write_b), ("r", add), ("w", read),
                ("r", ("@wait " if plain else "") + read), ("w", end)] + ([("r", "@drain")] if plain else []) + [
                ("s", read), ("s", refresh), ("s", read), ("s", fix_b), ("s", gone)]
            # A row that isn't committed isn't in it.
            yield f"refresh/{name}/{end}/open_row", [*start, ("r", "begin"), ("r", add), ("w", refresh), ("r", end), ("s", read),
                ("w", refresh), ("s", read), ("s", gone)]
            for second in refreshes:
                yield f"refresh/{name}/{end}/then_{second}", [*start, ("w", "begin"), ("w", refresh), ("r", "@wait " + refreshes[second]),
                    ("s", write_b), ("s", fix_b), ("w", end), ("r", "@drain"), ("s", read), ("s", gone)]
            # The table below it changes, before and after.
            for what, change in (("alter", "alter table iso_new add column x int default 5"), ("truncate", "truncate iso_new"),
                                 ("rename", "alter table iso_new rename column v to y")):
                yield f"refresh/{name}/{end}/after_{what}", [*start, ("r", "begin"), ("r", change), ("w", "@wait " + refresh), ("r", end),
                    ("w", "@drain"), ("s", read), ("s", gone)]
                yield f"refresh/{name}/{end}/before_{what}", [*start, ("w", "begin"), ("w", refresh), ("r", "@wait " + change), ("w", end),
                    ("r", "@drain"), ("s", refresh), ("s", read), ("s", gone)]
            # So does the view itself.
            for what, change in (("drop", "drop materialized view iso_new_m"), ("rename_it", "alter materialized view iso_new_m rename to iso_new_n"),
                                 ("index", "create index on iso_new_m(v)")):
                yield f"refresh/{name}/{end}/after_{what}", [*start, ("r", "begin"), ("r", change), ("w", "@wait " + refresh), ("r", end),
                    ("w", "@drain"), ("s", read), ("s", gone)]
                yield f"refresh/{name}/{end}/before_{what}", [*start, ("w", "begin"), ("w", refresh), ("r", "@wait " + change), ("w", end),
                    ("r", "@drain"), ("s", read), ("s", gone)]
        yield f"refresh/{name}/after_reader", [*start, ("r", "begin"), ("r", read), ("w", ("@wait " if plain else "") + refresh), ("s", write_b),
            ("s", fix_b), ("r", read), ("r", "commit")] + ([("w", "@drain")] if plain else []) + [("s", read), ("s", gone)]
        yield f"refresh/{name}/savepoint", [*start, ("w", "begin"), ("w", "savepoint x"), ("w", refresh), ("w", "rollback to x"), ("r", read),
            ("w", read), ("w", refresh), ("w", "commit"), ("s", read), ("s", gone)]
        yield f"refresh/{name}/own_rows", [*start, ("w", "begin"), ("w", add), ("w", refresh), ("w", "delete from iso_new where k=2"), ("w", refresh),
            ("s", write_b), ("w", read), ("w", "commit"), ("s", read), ("s", fix_b), ("s", gone)]
        yield f"refresh/{name}/lock_timeout", [*start, ("r", "begin"), ("r", "lock table iso_new"), ("w", "set lock_timeout='50ms'"), ("w", refresh),
            ("w", "reset lock_timeout"), ("r", "commit"), ("s", read), ("s", gone)]
        yield f"refresh/{name}/nothing_new", [*start, ("s", refresh), ("w", "begin"), ("w", refresh), ("s", write_b), ("w", "commit"), ("s", read),
            ("s", fix_b), ("s", gone)]
        # The query fails, and nobody is worse off.
        bad = "create materialized view iso_new_n as select k, 1/(v-40) as v from iso_new; create unique index on iso_new_n(k)"
        yield f"refresh/{name}/fails", [*start, ("s", bad), ("s", add), ("w", "begin"), ("w", refresh.replace("_m", "_n")), ("s", write_b),
            ("w", "commit"), ("s", "select * from iso_new_n order by k"), ("s", fix_b), ("s", gone)]
        # Rows that a unique index refuses.
        twice = "create table iso_new2(a int, b int); create materialized view iso_new_n as select * from iso_new2; create unique index on iso_new_n(a)"
        for rows in ("(1,1),(1,1)", "(1,1),(1,2)", "(1,null),(1,null)", "(null,1),(null,1)", "(null,null),(null,null),(1,1)"):
            yield f"refresh/{name}/twice/{rows}", [*start, ("s", twice), ("s", f"insert into iso_new2 values{rows}"), ("w", refresh.replace("_m", "_n")),
                ("s", "select * from iso_new_n order by 1,2"), ("w", refresh.replace("_m", "_n")), ("s", "select * from iso_new_n order by 1,2"), ("s", gone)]
        # Through a routine, and through a view on top.
        yield f"refresh/{name}/routine", [*start, ("w", "begin"), ("w", f"do $$ begin insert into iso_new values(5,50); {refresh}; end $$"),
            ("w", read), ("w", "commit"), ("s", read), ("s", gone)]
        yield f"refresh/{name}/view_above", [*start, ("s", "create view iso_new_v as select sum(v) from iso_new_m"), ("w", "begin"), ("w", refresh),
            ("r", ("@wait " if plain else "") + "select * from iso_new_v"), ("w", "commit")] + ([("r", "@drain")] if plain else []) + [
            ("s", "select * from iso_new_v"), ("s", gone)]
    # Without data it can't be read, and with it again.
    for end in ("commit", "rollback"):
        yield f"refresh/no_data/{end}", [*start, ("w", "begin"), ("w", refreshes["plain"] + " with no data"), ("s", write_b), ("r", "@wait " + read),
            ("w", end), ("r", "@drain"), ("s", kept), ("w", "begin"), ("w", refreshes["plain"]), ("s", fix_b), ("r", "@wait " + read), ("w", "commit"),
            ("r", "@drain"), ("s", kept), ("s", gone)]
        yield f"refresh/no_data/{end}/then_concurrently", [*start, ("w", "begin"), ("w", refreshes["plain"] + " with no data"),
            ("r", "@wait " + refreshes["concurrently"]), ("w", end), ("r", "@drain"), ("s", kept), ("s", gone)]
    # Only CONCURRENTLY needs a unique index.
    yield "refresh/concurrently/no_index", [*start, ("w", "begin"), ("w", "drop index iso_new_m_k_idx"), ("r", "@wait " + refreshes["concurrently"]),
        ("w", "commit"), ("r", "@drain"), ("s", read), ("s", gone)]
    # A kept snapshot keeps the rows that it had.
    yield "refresh/concurrently/snapshot", [*start, ("r", "begin isolation level repeatable read"), ("r", read), ("w", refreshes["concurrently"]),
        ("r", read), ("r", "commit"), ("r", read), ("s", gone)]
    # Two that wait for each other.
    pair = "create materialized view iso_new_n as select k from iso_new; create unique index on iso_new_n(k)"
    yield "refresh/apart", [*start, ("s", pair), ("w", "begin"), ("r", "begin"), ("w", refreshes["plain"]), ("r", "refresh materialized view iso_new_n"),
        ("s", write_b), ("r", "commit"), ("w", "commit"), ("s", read), ("s", "select * from iso_new_n order by k"), ("s", fix_b), ("s", gone)]


def serializable():
    """Serializable snapshot isolation (SSI): concurrent execution with
    rw-antidependency tracking and 40001 on dangerous structures.
    Separate tables iso_a/iso_b/iso_c isolate true SSI conflicts from
    PostgreSQL's heap-page lock granularity."""
    SER = "begin isolation level serializable"
    ra = "select v from iso_a where k=1"
    rb = "select v from iso_b where k=1"
    rc = "select v from iso_c where k=1"
    ua = "update iso_a set v=v+1 where k=1"
    ub = "update iso_b set v=v+1 where k=1"
    uc = "update iso_c set v=v+1 where k=1"
    abc = "select (select v from iso_a where k=1),(select v from iso_b where k=1),(select v from iso_c where k=1)"
    # Classic 2-txn write skew (separate tables: zero page-lock aliasing).
    yield "ser/write_skew", [
        ("r", SER), ("s", SER), ("r", ra), ("s", rb),
        ("r", ub), ("s", ua), ("r", "commit"), ("s", "commit"), ("w", abc)]
    # Same-table write skew on iso_pair.
    yield "ser/write_skew_same_table", [
        ("r", SER), ("s", SER),
        ("r", "select v from iso_pair where k=1"),
        ("s", "select v from iso_pair where k=2"),
        ("r", "update iso_pair set v=v+1 where k=2"),
        ("s", "update iso_pair set v=v+1 where k=1"),
        ("r", "commit"), ("s", "commit"), ("w", PAIR)]
    # Second reader reads after the first writer already committed (must still detect rw-edge).
    yield "ser/write_skew_late_read", [
        ("r", SER), ("s", SER), ("r", rb), ("s", rb),
        ("s", ua), ("s", "commit"), ("r", ra), ("r", ub), ("r", "commit"), ("w", abc)]
    # Phantom write skew via sequential scan + disjoint inserts.
    yield "ser/write_skew_insert", [
        ("r", SER), ("s", SER), ("r", BALANCE), ("s", BALANCE),
        ("r", "insert into iso_pair values(5,10,'r')"),
        ("s", "insert into iso_pair values(6,10,'s')"),
        ("r", "commit"), ("s", "commit"), ("w", PAIR)]
    # Phantom write skew via secondary btree index range scan + disjoint inserts.
    rng = "select count(*) from iso_pair where v>=40 and v<=60"
    yield "ser/write_skew_index_range", [
        ("r", SER), ("s", SER), ("r", rng), ("s", rng),
        ("r", "insert into iso_pair values(5,45,'r')"),
        ("s", "insert into iso_pair values(6,55,'s')"),
        ("r", "commit"), ("s", "commit"), ("w", PAIR)]
    # Fekete read-only anomaly: pivot commits before reader reads overwritten row.
    yield "ser/read_only_anomaly", [
        ("r", SER), ("s", SER), ("r", ra), ("s", ra),
        ("s", ua), ("s", "commit"),
        ("w", SER), ("w", ra),
        ("r", ub), ("r", "commit"),
        ("w", rb), ("w", "commit"), ("m", abc)]
    # Fekete read-only anomaly: reader reads before pivot commits; pivot aborts.
    yield "ser/read_only_anomaly_pivot", [
        ("r", SER), ("s", SER), ("r", ra), ("s", ra),
        ("s", ua), ("s", "commit"),
        ("w", SER), ("w", ra), ("w", rb),
        ("r", ub), ("r", "commit"), ("w", "commit"), ("m", abc)]
    # Disjoint reads and writes on separate tables commit together.
    yield "ser/disjoint_ok", [
        ("r", SER), ("s", SER), ("r", ra), ("s", rb),
        ("r", ua), ("s", ub), ("r", "commit"), ("s", "commit"), ("w", abc)]
    # Disjoint point probes + disjoint inserts on separate tables commit together.
    yield "ser/disjoint_insert", [
        ("r", SER), ("s", SER), ("r", ra), ("s", rb),
        ("r", "insert into iso_a values(5,10)"),
        ("s", "insert into iso_b values(6,10)"),
        ("r", "commit"), ("s", "commit"),
        ("w", "select count(*) from iso_a"), ("w", "select count(*) from iso_b")]
    # Single writer + concurrent reader: no dangerous structure, both commit.
    yield "ser/ro_safe", [
        ("r", SER + " read only"), ("s", SER), ("r", PAIR),
        ("s", "update iso_pair set v=v+1 where k=1"), ("s", "commit"),
        ("r", PAIR), ("r", "commit"), ("w", PAIR)]
    # Aborted peer does not cause spurious 40001.
    yield "ser/abort_clears", [
        ("r", SER), ("s", SER), ("r", ra), ("s", rb),
        ("r", "rollback"), ("s", ua), ("s", "commit"), ("w", abc)]
    # A lost update inside a savepoint. Rails runs the first of these.
    # Without the read before it PostgreSQL goes on; here 40001 comes then too (docs/mvcc.md).
    lost = [("r", "savepoint x"), ("s", "commit"), ("r", "update iso_a set v=v+4"),
        ("r", "select 1"), ("r", "rollback to x"), ("r", "insert into iso_b values(6,10)"), ("r", "commit"),
        ("w", abc), ("w", "select count(*) from iso_a"), ("w", "select count(*) from iso_b")]
    first = [("s", SER), ("s", "update iso_a set v=v+1"), ("r", SER), ("r", "select v from iso_a limit 1")]
    add = ("r", "insert into iso_a values(5,3)")
    yield "ser/savepoint_insert", first + lost[:1] + [add] + lost[1:]
    yield "ser/savepoint_update", first + lost
    yield "ser/savepoint_outer_insert", first + [add] + lost
    yield "ser/savepoint_undone_insert", first + lost[:1] + [add, ("r", "rollback to x")] + lost[1:]
    yield "ser/savepoint_repeatable", first[:2] + [("r", RR), first[3]] + lost[:1] + [add] + lost[1:]
    # 3-transaction pure rw-cycle on separate tables.
    yield "ser/three_cycle", [
        ("r", SER), ("s", SER), ("w", SER),
        ("r", ra), ("s", rb), ("w", rc),
        ("r", ub), ("s", uc), ("w", ua),
        ("r", "commit"), ("s", "commit"), ("w", "commit"), ("m", abc)]
    # pg_locks exposes SIReadLock entries while a SERIALIZABLE transaction is active.
    yield "ser/siread_locks", [
        ("r", SER), ("r", ra),
        ("m", "select count(*) > 0 from pg_locks where mode='SIReadLock' and granted"),
        ("r", "rollback"),
        ("m", "select count(*) from pg_locks where mode='SIReadLock'")]


def counters():
    """nextval is not transactional: values are never handed out twice,
    whatever the outcome of the transaction that took them."""
    seq = "select nextval('iso_seq')"
    for level in ("begin", RR):
        yield "seq/abort/" + level, [("r", level), ("r", seq), ("w", "begin"), ("w", seq),
            ("r", "rollback"), ("w", seq), ("w", "commit"), ("s", "select currval('iso_seq')"),
            ("s", seq), ("r", "select lastval()"), ("r", "select currval('iso_seq')"),
            ("s", "select last_value,is_called from iso_seq")]
        for table in ("iso_serial", "iso_ident"):
            ins = f"insert into {table}(v) values(1) returning id"
            yield f"seq/{table}/{level}", [("w", f"delete from {table}"), ("r", level), ("r", ins), ("w", level), ("w", ins),
                ("s", ins), ("r", "rollback"), ("w", ins), ("w", "commit"), ("s", ins),
                ("s", f"select id,v from {table} order by id")]
    yield "seq/setval", [("r", "begin"), ("r", "select setval('iso_seq',100)"), ("w", seq),
        ("r", "rollback"), ("w", seq), ("s", "select setval('iso_seq',7,false)"), ("w", seq),
        ("w", "select last_value,is_called from iso_seq")]
    yield "seq/readonly", [("r", "begin read only"), ("r", seq), ("r", "rollback"),
        ("r", "begin read only"), ("r", "select setval('iso_seq',1)"), ("r", "rollback")]


def upserts():
    """Speculative insertion: wait for an in-progress inserter or updater,
    then update or insert; repeatable read fails when the row it would
    update is invisible to its snapshot."""
    new = "insert into iso_pair values(5,1,'u') on conflict(k) do update set v=iso_pair.v+excluded.v returning k,v"
    old = "insert into iso_pair values(1,1,'u') on conflict(k) do update set v=iso_pair.v+excluded.v returning k,v"
    nothing = "insert into iso_pair values(5,1,'u') on conflict do nothing returning k"
    for label, level in (("rc", "begin"), ("rr", RR)):
        for decision in ("commit", "rollback"):
            # Both orders: the second session upserts after the first.
            yield f"upsert/{label}/insert/{decision}", [("r", level), ("s", level), ("s", PAIR),
                ("r", new), ("s", "@wait " + new), ("r", decision), ("s", "@drain"), ("s", "commit"), ("w", PAIR)]
            yield f"upsert/{label}/nothing/{decision}", [("r", level), ("s", level), ("s", PAIR),
                ("r", new), ("s", "@wait " + nothing), ("r", decision), ("s", "@drain"), ("s", "commit"), ("w", PAIR)]
            for kind, first in (("update", "update iso_pair set v=v+1 where k=1"),
                                ("delete", "delete from iso_pair where k=1"),
                                ("upsert", old)):
                yield f"upsert/{label}/{kind}/{decision}", [("r", level), ("s", level), ("s", PAIR),
                    ("r", first), ("s", "@wait " + old), ("r", decision), ("s", "@drain"),
                    ("s", PAIR), ("s", "commit"), ("w", PAIR)]
        yield f"upsert/{label}/invisible", [("s", level), ("s", PAIR),
            ("w", "insert into iso_pair values(5,9,'w')"), ("s", nothing), ("s", "rollback"),
            ("s", level), ("s", PAIR), ("w", "update iso_pair set v=v+1 where k=1"), ("s", old),
            ("s", "rollback"), ("w", PAIR)]
    # Only an update of a key column keeps others from referring to the row.
    refer = "insert into iso_child values(1)"
    yield "upsert/refer", [("r", "begin"), ("r", old), ("s", refer), ("r", "rollback"),
        ("r", "begin"), ("r", "insert into iso_pair values(1,1,'u') on conflict(k) do update set k=excluded.k,v=2"),
        ("s", "@wait " + refer), ("r", "commit"), ("s", "@drain"), ("w", "select * from iso_child"), ("w", PAIR)]
    yield "upsert/twice", [("r", "insert into iso_pair values(5,1,'a'),(5,2,'b') on conflict(k) do update set v=excluded.v"),
        ("r", "insert into iso_pair values(5,1,'a'),(5,2,'b') on conflict do nothing returning k,v"),
        ("r", PAIR)]
    yield "upsert/where", [("r", "insert into iso_pair values(1,5,'x') on conflict(k) do update set v=99 where iso_pair.v>100 returning v"),
        ("r", "insert into iso_pair values(1,5,'x') on conflict(k) do update set v=excluded.v+iso_pair.v where iso_pair.v<100 returning k,v,payload"),
        ("r", "insert into iso_pair values(1,5,'x') on conflict on constraint iso_pair_pkey do nothing"),
        ("r", PAIR)]


def cursors():
    """A cursor reads the snapshot of its DECLARE, whatever commits later."""
    write = "update iso_pair set v=v+1 where k=1; delete from iso_pair where k=2; insert into iso_pair values(3,3,'n')"
    for label, level in (("rc", "begin"), ("rr", RR)):
        yield f"cursor/{label}/snapshot", [("r", level), ("r", "declare c scroll cursor for " + PAIR),
            ("r", "fetch 1 in c"), ("w", write), ("r", "fetch all in c"), ("r", "fetch backward all in c"),
            ("r", PAIR), ("r", "commit"), ("r", PAIR)]
    yield "cursor/hold", [("r", "declare h cursor with hold for " + PAIR), ("w", write),
        ("r", "fetch all in h"), ("r", "close h"), ("r", PAIR)]
    yield "cursor/for-update", [("r", "begin"), ("r", "declare c cursor for select k,v from iso_pair where k=1 for update"),
        ("r", "fetch all in c"), ("s", "@wait update iso_pair set v=v+1 where k=1"), ("r", "commit"),
        ("s", "@drain"), ("w", PAIR)]
    # After a write of its transaction, too, and nobody else waits for it.
    all_rows, other = "select k,v from iso_pair", "update iso_pair set v=v+7 where k=2"
    here = " where current of c returning k,v"
    for label, level in (("rc", "begin"), ("rr", RR)):
        yield f"cursor/{label}/after-write", [("r", level), ("r", "update iso_pair set v=v+1 where k=1"),
            ("r", "insert into iso_pair values(3,3,'n')"), ("r", "declare c scroll cursor for " + all_rows + " where k<9 order by k"),
            ("s", other), ("w", "insert into iso_pair values(4,4,'n')"), ("r", "fetch 1 in c"),
            ("r", "update iso_pair set v=0 where k in (1,3)"), ("r", "delete from iso_pair where k=3"),
            ("r", "fetch all in c"), ("r", "fetch backward all in c"), ("r", "commit"), ("s", PAIR)]
        yield f"cursor/{label}/current-of", [("r", level), ("r", "update iso_pair set v=v+1 where k=1"),
            ("r", "insert into iso_pair values(3,3,'n')"), ("r", "declare c cursor for " + all_rows + " where k in (1,3) order by k"),
            ("s", other), ("r", "fetch 1 in c"), ("r", "update iso_pair set v=v+100" + here), ("r", "update iso_pair set v=v+100" + here),
            ("r", "fetch 1 in c"), ("s", other), ("r", "delete from iso_pair" + here), ("r", "delete from iso_pair" + here),
            ("r", "commit"), ("s", PAIR)]
        # Something in between that rattleDB runs on its serialized path.
        yield f"cursor/{label}/moved", [("r", level), ("r", "update iso_pair set payload=repeat('x',3000) where k=1"),
            ("r", "insert into iso_pair select k,k,repeat('y',3000) from generate_series(3,8) k"),
            ("r", "declare c cursor for " + all_rows + " where k in (1,2,5) order by k"), ("r", "fetch 1 in c"),
            ("r", "do $$ begin perform 1; end $$"), ("r", "savepoint a"), ("r", "update iso_pair set v=v+100" + here), ("r", "fetch 1 in c"),
            ("r", "update iso_pair set v=v+200" + here), ("r", "rollback to a"), ("r", "fetch 1 in c"),
            ("r", "delete from iso_pair" + here), ("r", "commit"), ("s", PAIR)]
        # Others delete or move the row that the cursor is on, and another gets its place.
        opened = [("r", level), ("r", "declare c cursor for " + all_rows + " where k<3 order by k"), ("r", "fetch 1 in c")]
        long = "update iso_pair set payload=repeat('x',5000) where k="
        closing = [("r", "update iso_pair set v=v+100" + here), ("r", "commit"), ("s", PAIR)]
        yield f"cursor/{label}/gone", opened + [("s", "delete from iso_pair where k=1"),
            ("s", "insert into iso_pair select k,k,'n' from generate_series(3,8) k")] + closing
        yield f"cursor/{label}/went", opened + [("s", long + "2"), ("s", long + "1"),
            ("s", "insert into iso_pair select k,k,'n' from generate_series(3,8) k"),
            ("r", "update iso_pair set v=v+100" + here)] + closing
        yield f"cursor/{label}/went-meanwhile", opened + [("s", long + "2"), ("s", "begin"), ("s", long + "1"),
            ("r", "@wait update iso_pair set v=v+100" + here), ("s", "commit"), ("r", "@drain"), ("r", "commit"), ("s", PAIR)]
        yield f"cursor/{label}/went-meanwhile-deleted", opened + [("s", long + "2"), ("s", "begin"), ("s", long + "1"),
            ("r", "@wait delete from iso_pair where current of c returning ctid is null, v"), ("s", "commit"), ("r", "@drain"), ("r", "commit"), ("s", PAIR)]
        yield f"cursor/{label}/gone-meanwhile", opened + [("s", "begin"), ("s", "delete from iso_pair where k=1"),
            ("r", "@wait delete from iso_pair" + here), ("s", "commit"), ("r", "@drain"), ("r", "commit"), ("s", PAIR)]
        yield f"cursor/{label}/went-own", [("r", level), ("r", "update iso_pair set v=v+1 where k=2")] + opened[1:] + [
            ("s", long + "1"), ("s", "insert into iso_pair select k,k,'n' from generate_series(3,8) k"),
            ("r", "update iso_pair set v=v+100" + here), ("r", "fetch 1 in c")] + closing
        yield f"cursor/{label}/went-serialized", opened + [("s", long + "2"), ("s", long + "1"),
            ("s", "insert into iso_pair select k,k,'n' from generate_series(3,8) k"), ("r", "do $$ begin perform 1; end $$"),
            ("r", "update iso_pair set v=v+100,payload='s'" + here), ("r", "delete from iso_pair" + here), ("r", "commit"), ("s", PAIR)]
        yield f"cursor/{label}/own-place", opened + [("r", "delete from iso_pair where k=1"),
            ("r", "insert into iso_pair select k,k,'n' from generate_series(3,8) k")] + closing
        yield f"cursor/{label}/own-place-serialized", [("r", level), ("r", "do $$ begin perform 1; end $$"),
            ("r", "create temp table iso_t(a int)")] + opened[1:] + [("r", "delete from iso_pair where k=1"),
            ("r", "insert into iso_pair select k,k,'n' from generate_series(3,8) k")] + closing
        for lock in ("key share", "no key update"):
            yield f"cursor/{label}/for-{lock.replace(' ','-')}", [("r", level),
                ("r", "declare c cursor for " + all_rows + " where k=1 for " + lock), ("r", "fetch 1 in c"),
                ("s", long + "2"), ("s", "insert into iso_pair select k,k,'n' from generate_series(3,8) k"),
                ("r", "update iso_pair set v=v+100,payload=repeat('y',6000)" + here), ("r", "update iso_pair set v=v+100" + here),
                ("r", "commit"), ("s", PAIR)]
    yield "cursor/after-write/for-update", [("r", "begin"), ("r", "update iso_pair set v=v+1 where k=1"),
        ("r", "declare c cursor for " + all_rows + " where k=1 for update"), ("s", other), ("r", "fetch all in c"),
        ("s", "@wait update iso_pair set v=v+1 where k=1"), ("r", "rollback"), ("s", "@drain"), ("w", PAIR)]
    yield "cursor/after-write/hold", [("r", "begin"), ("r", "update iso_pair set v=v+1 where k=1"),
        ("r", "declare h cursor with hold for " + PAIR), ("s", other), ("r", "commit"), ("s", other), ("r", "fetch all in h"),
        ("r", "close h"), ("r", PAIR)]


def arbiters():
    """ON CONFLICT asks the arbiters first, one after the other: a row found
    there isn't inserted, so who holds another unique key of it doesn't matter."""
    create = ("create table iso_new(k int primary key, a int unique, b int unique, v int); "
              "insert into iso_new values(1,1,1,0),(2,2,2,0)")
    look = "select k,a,b,v from iso_new order by k"
    held = "insert into iso_new values(3,3,3,0)"
    update = " on conflict(k) do update set v=iso_new.v+1 returning k,a,b,v"
    ins = "insert into iso_new values"
    for label, level in (("rc", "begin"), ("rr", RR)):
        for decision in ("commit", "rollback"):
            def after(*steps):
                return [("s", create), ("w", "begin"), ("w", held), ("r", level)] + list(steps) + [
                    ("r", "commit"), ("s", look), ("s", "drop table iso_new")]
            for name, sql in (("update", ins + "(1,3,9,0)" + update),
                              ("nothing", ins + "(1,3,9,0) on conflict(k) do nothing returning k"),
                              ("where", ins + "(1,3,9,0) on conflict(k) do update set v=9 where iso_new.v>5 returning k"),
                              ("untargeted", ins + "(1,3,9,0) on conflict do nothing returning k"),
                              ("middle", ins + "(4,2,3,0) on conflict do nothing returning k")):
                yield f"arbiter/{label}/found/{name}/{decision}", after(("r", sql), ("w", decision))
            for name, sql in (("missing", ins + "(4,3,4,0)" + update),
                              ("missing-nothing", ins + "(4,3,4,0) on conflict(k) do nothing returning k"),
                              ("untargeted", ins + "(4,3,1,0) on conflict do nothing returning k"),
                              ("last", ins + "(4,4,3,0) on conflict do nothing returning k"),
                              ("same", ins + "(3,3,3,0)" + update),
                              ("moves", ins + "(1,9,9,0) on conflict(k) do update set a=3 returning k,a,b,v"),
                              ("two-rows", ins + "(1,3,9,0),(4,4,3,0)" + update)):
                yield f"arbiter/{label}/waits/{name}/{decision}", after(("r", "@wait " + sql), ("w", decision), ("r", "@drain"))
    # Each has the key that the other needs after its arbiter.
    for name, target in (("update", update), ("nothing", " on conflict(k) do nothing returning k")):
        yield f"arbiter/deadlock/{name}", [("s", create), ("w", "set deadlock_timeout='10s'"), ("r", "set deadlock_timeout='100ms'"),
            ("w", "begin"), ("r", "begin"), ("w", ins + "(3,30,30,0)"), ("r", ins + "(4,40,40,0)"),
            ("w", "@wait " + ins + "(5,40,5,0)" + target), ("r", ins + "(6,30,6,0)" + target), ("r", "rollback"),
            ("w", "@drain"), ("w", "commit"), ("s", look), ("s", "drop table iso_new"),
            ("w", "reset deadlock_timeout"), ("r", "reset deadlock_timeout")]


def merges():
    """MERGE against a concurrent writer of its target rows: READ COMMITTED
    joins and tests WHEN conditions on the newest version and loses no
    update; repeatable read fails instead."""
    add = ("merge into iso_pair t using (values(1,1),(5,1)) s(k,v) on t.k=s.k "
           "when matched then update set v=t.v+s.v "
           "when not matched then insert values(s.k,s.v,'m') returning merge_action(),t.k,t.v")
    pick = ("merge into iso_pair t using (values(1,1)) s(k,v) on t.k=s.k "
            "when matched and t.v=40 then update set v=t.v+s.v "
            "when matched then delete "
            "when not matched then insert values(9,s.v,'n') returning merge_action(),t.k,t.v")
    firsts = (("update", "update iso_pair set v=v+100 where k=1"),
              ("key", "update iso_pair set k=3 where k=1"),
              ("delete", "delete from iso_pair where k=1"),
              ("insert", "insert into iso_pair values(5,7,'r')"),
              ("merge", add))
    for label, level in (("rc", "begin"), ("rr", RR)):
        for decision in ("commit", "rollback"):
            for kind, first in firsts:
                # Only `add` has a source row for the inserted key.
                for name, second in (("add", add), ("pick", pick))[:1 if kind == "insert" else 2]:
                    yield f"merge/{label}/{kind}/{name}/{decision}", [("r", level), ("s", level), ("s", PAIR),
                        ("r", first), ("s", "@wait " + second), ("r", decision), ("s", "@drain"),
                        ("s", PAIR), ("s", "commit"), ("w", PAIR)]
            # An UPDATE that arrives second waits for the MERGE.
            yield f"merge/{label}/first/{decision}", [("r", level), ("s", level), ("s", PAIR), ("r", add),
                ("s", "@wait update iso_pair set v=v+100 where k=1"), ("r", decision), ("s", "@drain"),
                ("s", PAIR), ("s", "commit"), ("w", PAIR)]


def soft_deadlocks():
    """A cycle that only the order of a lock's line makes: the waiter behind
    passes it, as PostgreSQL reorders the queue."""
    hold = "select pg_advisory_xact_lock(77)"
    index = "create index iso_soft on iso_pair(v)"
    change = "update iso_pair set v=v+1 where k=1"
    yield "soft/advisory", [("s", "begin"), ("s", hold), ("r", "begin"), ("r", change),
        ("r", "@wait " + hold), ("w", "@wait " + index), ("s", "update iso_a set v=v+1 where k=1"),
        ("s", "commit"), ("r", "@drain"), ("r", "commit"), ("w", "@drain"), ("w", "drop index iso_soft")]


def late_parents():
    """A child of a parent that was deleted after the snapshot."""
    child = "insert into iso_child values(1)"
    for level, begin in [("rc", "begin"), ("rr", RR), ("serializable", "begin isolation level serializable")]:
        for label, statement in [("insert", child), ("copy", "@copy copy iso_child from stdin\n1\n"),
                                 ("deferred", "insert into iso_defer values(1)")]:
            yield f"late_parent/{label}/{level}", [("r", begin), ("r", PAIR),
                ("w", "delete from iso_pair where k=1"), ("r", statement), ("r", "commit"),
                ("s", "select k from iso_child union all select k from iso_defer")]


def writers():
    """Writes that run privately beside other writers: MERGE and COPY FROM
    wait only for the rows and keys that they need."""
    child = "select k from iso_child order by k"
    fired = "select k,op,by from iso_log order by k,op,by"
    copy = lambda table, *rows: f"@copy copy {table} from stdin\n" + "".join(r + "\n" for r in rows)
    pair = lambda *keys: copy("iso_pair", *(f"{k}\t{k}\tc" for k in keys))
    upsert = lambda k, v: (f"merge into iso_pair t using (values({k},{v})) s(k,v) on t.k=s.k "
                           "when matched then update set v=t.v+s.v when not matched then insert values(s.k,s.v,'m')")
    # The row leaves the join: its source row then has no match, and the
    # target row none by source.
    leave = ("merge into iso_pair t using (values(1,40)) s(k,v) on t.k=s.k and t.v=s.v "
             "when matched then delete "
             "when not matched by source and t.k<10 then update set payload='s' "
             "when not matched then insert values(5,s.v,'n') returning merge_action(),t.k,t.v,t.payload")
    adopt = ("merge into iso_child t using (values(1)) s(k) on t.k=s.k "
             "when not matched then insert values(s.k)")
    for label, level in (("rc", "begin"), ("rr", RR)):
        held = [("r", level), ("s", level), ("s", PAIR)]
        done = [("s", "@drain"), ("s", "commit"), ("w", PAIR)]
        for decision in ("commit", "rollback"):
            def beside(name, first, second, look=PAIR):
                return f"writers/{name}/{label}/{decision}", held + [("r", first), ("s", "@wait " + second),
                    ("r", decision), ("s", "@drain"), ("s", "commit"), ("w", look)]
            yield beside("merge/new-key", upsert(5, 1), upsert(5, 2))
            yield beside("merge/reverse-key", upsert(5, 2), upsert(5, 1))
            yield beside("merge/same-row", upsert(1, 1), upsert(1, 2))
            yield beside("merge/leaves-value", "update iso_pair set v=41 where k=1", leave)
            yield beside("merge/leaves-key", "update iso_pair set k=3 where k=1", leave)
            yield beside("merge/leaves-delete", "delete from iso_pair where k=1", leave)
            yield beside("merge/parent-gone", "delete from iso_pair where k=1", adopt, child)
            yield beside("merge/child-first", adopt, "delete from iso_pair where k=1", child)
            yield beside("copy/new-key", pair(5), pair(6, 5))
            yield beside("copy/insert", "insert into iso_pair values(5,1,'r')", pair(5))
            yield beside("copy/then-insert", pair(5), "insert into iso_pair values(5,1,'s')")
            yield beside("copy/deleted-key", "delete from iso_pair where k=1", pair(1))
            yield beside("copy/parent-gone", "delete from iso_pair where k=1", copy("iso_child", "1"), child)
            yield beside("copy/child-first", copy("iso_child", "1"), "delete from iso_pair where k=1", child)
        for order in ("first", "second"):
            ends = [("r", "commit"), ("s", "commit")]
            if order == "second":
                ends.reverse()
            for name, first, second in (("copy/apart", pair(5), pair(6)),
                                        ("copy/beside-update", pair(5), "update iso_pair set v=v+1 where k=1"),
                                        ("merge/apart", upsert(1, 1), upsert(2, 1)),
                                        ("merge/beside-insert", upsert(1, 1), "insert into iso_pair values(5,1,'s')")):
                yield f"writers/{name}/{label}/{order}", held + [("r", first), ("s", second)] + ends + [("w", PAIR)]
        # Nothing is locked against other writers while a client sends.
        yield f"writers/copy/slow/{label}", held + [("r", "@copy-begin copy iso_pair from stdin"),
            ("w", "update iso_pair set v=v+1 where k=1"), ("w", pair(7)), ("w", upsert(2, 1)),
            ("s", "delete from iso_pair where k=2"), ("s", "commit"),
            ("r", "@copy-end 5\t1\tc\n"), ("r", "commit"), ("w", PAIR)]
        yield f"writers/copy/slow-taken/{label}", held + [("r", "@copy-begin copy iso_pair from stdin"),
            ("w", "insert into iso_pair values(5,9,'w')"), ("r", "@copy-end 5\t1\tc\n"), ("r", "rollback"),
            ("s", "commit"), ("w", PAIR)]
        yield f"writers/copy/savepoint/{label}", held + [("r", pair(5)), ("r", "savepoint x"), ("r", pair(6)),
            ("s", "@wait " + pair(6)), ("r", "rollback to x"), ("s", "@drain"), ("s", "commit"), ("r", "commit"),
            ("w", PAIR)]
        # TRUNCATE of the transaction's own table keeps nobody out.
        yield f"writers/truncate/{label}", held + [("r", "create table iso_made(k serial primary key, v int)"),
            ("r", "insert into iso_made(v) values(1),(2)"), ("r", "truncate iso_made restart identity"),
            ("r", "insert into iso_made(v) values(3) returning k,v"), ("w", "update iso_pair set v=v+1 where k=1"),
            ("s", "delete from iso_pair where k=2"), ("s", "commit"), ("r", "select * from iso_made"),
            ("r", "rollback"), ("w", PAIR)]
        yield f"writers/copy/trigger/{label}", held + [("r", copy("iso_fire", "5\t1", "6\t1")),
            ("s", copy("iso_fire", "7\t1")), ("r", "commit"), ("s", "commit"), ("w", fired)]


    # SERIALIZABLE tracks what these writes read: each pair below is a write skew.
    level = "begin isolation level serializable"
    total = lambda into, source: (f"merge into {into} t using (select sum(v) as v from {source}) s on t.k=1 "
                                  "when matched then update set v=s.v")
    absent = ("merge into iso_pair t using (values(5)) s(k) on t.k=s.k "
              "when matched then update set v=0 when not matched then do nothing")
    for name, first, second in (
            ("merge", [total("iso_a", "iso_b")], [total("iso_b", "iso_a")]),
            ("merge-absent", [absent, "update iso_a set v=v+1 where k=1"],
             ["select v from iso_a where k=1", "insert into iso_pair values(5,1,'s')"]),
            ("copy", ["select sum(v) from iso_pair where k<10", copy("iso_c", "7\t7")],
             ["select sum(v) from iso_c", pair(7)])):
        yield f"writers/serializable/{name}", [("r", level), ("s", level), *(("r", q) for q in first),
            *(("s", q) for q in second), ("r", "commit"), ("s", "commit"), ("w", PAIR)]


def bulk_updates():
    """An UPDATE of many rows locks them together. For a row that somebody
    else has, it waits, and goes on from what that one became."""
    fill = "insert into iso_pair select g,g,'p' from generate_series(100,299) g"
    look = "select k,v,payload from iso_pair where k<10 or k between 148 and 152 or k>300 order by k"
    total = "select count(*),sum(v),sum(length(payload)) from iso_pair"
    every = "update iso_pair set payload=payload||'s'"
    some = "update iso_pair set payload=payload||v where v<>41 and k>=100"
    joined = "update iso_pair t set payload=payload||x.g from generate_series(1,300) x(g) where x.g=t.k and t.v<200"
    changes = {"value": "update iso_pair set v=41 where k=150", "text": "update iso_pair set payload='r' where k=150",
               "key": "update iso_pair set k=301 where k=150", "gone": "delete from iso_pair where k=150",
               "moved": "update iso_pair set payload=repeat('r',5000) where k between 149 and 150",
               "bulk": "update iso_pair set payload=payload||'r' where k>=150"}
    for label, level in (("rc", "begin"), ("rr", RR)):
        start = [("w", fill), ("r", level), ("s", level), ("s", PAIR + " limit 1")]
        done = [("s", "@drain"), ("s", "commit"), ("w", look), ("w", total)]
        for decision in ("commit", "rollback"):
            for name, first in changes.items():
                for way, second in (("every", every), ("some", some), ("joined", joined)):
                    yield f"bulk-update/{way}/{name}/{label}/{decision}", start + [
                        ("r", first), ("s", "@wait " + second), ("r", decision)] + done
                if name != "moved":
                    yield f"bulk-update/first/{name}/{label}/{decision}", start + [
                        ("r", every), ("s", "@wait " + first), ("r", decision)] + done
        # Whoever committed before the statement began is seen, or refused.
        for name, first in changes.items():
            yield f"bulk-update/before/{name}/{label}", start + [("r", first), ("r", "commit"), ("s", some), ("s", "commit"),
                ("w", look), ("w", total)]
        # A key that refers to a row doesn't hold up a change of its other columns.
        yield f"bulk-update/child/{label}", start + [("r", "insert into iso_child values(150)"), ("s", every), ("s", "commit"),
            ("r", "commit"), ("w", look)]



def bulk_deletes():
    """A DELETE of many rows locks them and their keys together. Others find
    each of them locked, and it finds what others have."""
    fill = ("create table iso_new(k int primary key, v int, note text); insert into iso_new select g, g, 'x' from generate_series(1,3000) g; "
        "create index iso_new_v on iso_new(v)")
    look = "select count(*),sum(k),sum(v),max(note) from iso_new"
    near = "select k,v,note from iso_new where k between 748 and 752 or v=9000 order by k"
    most, some = "delete from iso_new where k%10<>5", "delete from iso_new where v<2000 and k%10<>5"
    end = [("w", look), ("w", near), ("w", "drop table iso_new")]
    ones = {"value": "update iso_new set v=9000 where k=751", "text": "update iso_new set note='y' where k=751",
            "key": "update iso_new set k=9000 where k=751", "gone": "delete from iso_new where k=751",
            "locked": "select k from iso_new where k=751 for update", "shared": "select k from iso_new where k=751 for key share",
            "again": "delete from iso_new where k=751; insert into iso_new values(751,9000,'z')",
            "many": "update iso_new set note='y' where k between 700 and 760", "most": most}
    others = {"free": "update iso_new set v=9000 where k=755", "new": "insert into iso_new values(9000,9000,'z')",
              "skip": "select count(*),min(k) from (select k from iso_new for update skip locked) x",
              "seen": "select count(*) from iso_new"}
    later = {"value": "update iso_new set v=9000 where k=2001", "key": "update iso_new set k=9000 where k=2001", "gone": "delete from iso_new where k=2001",
             "locked": "select k from iso_new where k=2001 for update", "many": "update iso_new set note='y' where k>1000",
             "upsert": "insert into iso_new values(2001,9000,'z') on conflict(k) do update set v=9000",
             "next": "update iso_new set note='y' where k=752"}
    for label, level in (("rc", "begin"), ("rr", RR)):
        start = [("w", fill), ("r", level), ("s", level), ("s", "select count(*) from iso_new")]
        for decision in ("commit", "rollback"):
            for name, first in ones.items():
                for way, second in (("most", most), ("some", some)):
                    yield f"bulk-delete/{way}/{name}/{label}/{decision}", start + [
                        ("r", first), ("s", "@wait " + second), ("r", decision), ("s", "@drain"), ("s", "commit")] + end
                yield f"bulk-delete/first/{name}/{label}/{decision}", start + [
                    ("r", most), ("s", "@wait " + first), ("r", decision), ("s", "@drain"), ("s", "commit")] + end
            # Whoever has the row that it waits for still gets those behind it.
            for name, sql in later.items():
                yield f"bulk-delete/later/{name}/{label}/{decision}", start + [("r", "update iso_new set note='y' where k=751"), ("s", "@wait " + most),
                    ("r", sql), ("r", decision), ("s", "@drain"), ("s", "commit")] + end
            for key in (751, 755):
                step = [("s", f"insert into iso_new values({key},9000,'z')")] if key == 755 else [
                    ("s", f"@wait insert into iso_new values({key},9000,'z')"), ("r", decision), ("s", "@drain")]
                yield f"bulk-delete/insert/{key}/{label}/{decision}", start + [("r", most)] + step + [("s", "commit")] + (
                    [("r", decision)] if key == 755 else []) + end
            for name, sql in others.items():
                yield f"bulk-delete/beside/{name}/{label}/{decision}", start + [("r", most), ("s", sql), ("s", "commit"), ("r", decision)] + end
            # A savepoint gives all of them up, and what was locked before stays.
            yield f"bulk-delete/savepoint/{label}/{decision}", start + [("r", "update iso_new set v=v where k=1"), ("r", "savepoint a"), ("r", most),
                ("r", "rollback to a"), ("s", "delete from iso_new where k=751"), ("s", "@wait delete from iso_new where k=1"),
                ("r", decision), ("s", "@drain"), ("s", "commit")] + end
            # A row that somebody waits for is free after a savepoint, too.
            yield f"bulk-delete/given-back/{label}/{decision}", start + [("r", "savepoint a"), ("r", most),
                ("s", "@wait delete from iso_new where k=751"), ("r", "rollback to a"), ("s", "@drain"), ("s", decision), ("r", most), ("r", "commit")] + end
        yield f"bulk-delete/deadlock/{label}", start + [("r", "delete from iso_new where k<=1500"), ("s", "delete from iso_new where k>1500"),
            ("r", "@wait delete from iso_new where k>1500"), ("s", "delete from iso_new where k<=1500"), ("s", "rollback"), ("r", "@drain"),
            ("r", "commit")] + end
    # The insert of a key that refers to a row waits for it, but that DELETE goes row by row.
    yield "bulk-delete/child", [("w", fill), ("w", "create table iso_new2(k int references iso_new)"), ("r", "begin"), ("r", most),
        ("s", "@wait insert into iso_new2 values(751)"), ("r", "commit"), ("s", "@drain"), ("w", "drop table iso_new2")] + end


def bulk_inserts():
    """An INSERT of many rows locks their keys together. Others wait for one of
    them as for any other, and it waits for theirs at the row that has it."""
    fill = ("create table iso_new(k int primary key, v int unique, note text); "
        "insert into iso_new select g, g, 'old' from generate_series(5001,5100) g")
    load = lambda a, b, step=1, v="g": f"insert into iso_new select g, {v}, 'x' from generate_series({a},{b},{step}) g"
    look = "select count(*),sum(k),sum(v),min(note),max(note) from iso_new"
    near = "select k,v,note from iso_new where k between 749 and 752 or v between 749 and 752 or k>=9000 order by k"
    end = [("w", look), ("w", near), ("w", "drop table iso_new")]
    most, over = load(1, 3000), load(4001, 7000)
    ones = {"key": "insert into iso_new values(751,9000,'z')", "value": "insert into iso_new values(9000,751,'z')",
            "moved": "update iso_new set k=751 where k=5001", "set": "update iso_new set v=751 where k=5001",
            "twice": "insert into iso_new values(9000,751,'z'),(9001,752,'z'),(749,9002,'z')",
            "nothing": "insert into iso_new values(751,9000,'z') on conflict do nothing",
            "upsert": "insert into iso_new values(751,9000,'z') on conflict(k) do update set v=9000", "same": most, "over": load(700, 4000),
            "odd": load(1, 3001, 2, "g+10000")}
    old = {"gone": "delete from iso_new where k=5100", "all": "delete from iso_new", "away": "update iso_new set k=k+5000,v=v+5000",
           "locked": "select k from iso_new where k=5050 for update"}
    free = {"new": "insert into iso_new values(9000,9000,'z')", "old": "update iso_new set note='y' where k=5001", "behind": load(6001, 9000),
            "before": "insert into iso_new values(0,0,'z')", "unseen": "update iso_new set note='y' where k=751", "seen": "select count(*) from iso_new"}
    later = {"key": "insert into iso_new values(2001,9000,'z')", "value": "insert into iso_new values(9000,2001,'z')", "many": load(1500, 4000)}
    for label, level in (("rc", "begin"), ("rr", RR)):
        start = [("w", fill), ("r", level), ("s", level), ("s", "select count(*) from iso_new")]
        for decision in ("commit", "rollback"):
            for name, first in ones.items():
                yield f"bulk-insert/then/{name}/{label}/{decision}", start + [
                    ("r", first), ("s", "@wait " + most), ("r", decision), ("s", "@drain"), ("s", "commit")] + end
                if name != "same":
                    yield f"bulk-insert/first/{name}/{label}/{decision}", start + [
                        ("r", most), ("s", "@wait " + first), ("r", decision), ("s", "@drain"), ("s", "commit")] + end
            # Keys that others give up are free once they have committed.
            for name, first in old.items():
                into = load(5100, 8000) if name == "gone" else over
                step = [("s", into)] if name == "locked" else [("s", "@wait " + into), ("r", decision), ("s", "@drain")]
                yield f"bulk-insert/old/{name}/{label}/{decision}", start + [("r", first)] + step + [("s", "commit")] + (
                    [("r", decision)] if name == "locked" else []) + end
            # Whoever has the key that it waits for still gets those behind it.
            for name, sql in later.items():
                yield f"bulk-insert/later/{name}/{label}/{decision}", start + [("r", "insert into iso_new values(751,9001,'z')"), ("s", "@wait " + most),
                    ("r", sql), ("r", decision), ("s", "@drain"), ("s", "commit")] + end
            for name, sql in free.items():
                yield f"bulk-insert/beside/{name}/{label}/{decision}", start + [("r", most), ("s", sql), ("s", "commit"), ("r", decision)] + end
            yield f"bulk-insert/between/{label}/{decision}", start + [("r", load(1, 3001, 2)), ("s", load(2, 3002, 2)), ("s", "commit"), ("r", decision)] + end
            # A savepoint gives all of them up, and what was there before stays.
            yield f"bulk-insert/savepoint/{label}/{decision}", start + [("r", load(1, 100)), ("r", "savepoint a"), ("r", load(101, 3000)),
                ("r", "rollback to a"), ("s", "insert into iso_new values(751,751,'z')"), ("s", "@wait insert into iso_new values(1,9000,'z')"),
                ("r", decision), ("s", "@drain"), ("s", "commit")] + end
            yield f"bulk-insert/given-back/{label}/{decision}", start + [("r", "savepoint a"), ("r", most),
                ("s", "@wait insert into iso_new values(751,751,'z')"), ("r", "rollback to a"), ("s", "@drain"), ("s", decision), ("r", most), ("r", "commit")] + end
        yield f"bulk-insert/deadlock/{label}", start + [("r", load(1, 1500)), ("s", load(1501, 3000)),
            ("r", "@wait " + load(1501, 3000)), ("s", load(1, 1500)), ("s", "rollback"), ("r", "@drain"), ("r", "commit")] + end
    yield "bulk-insert/child", [("w", fill), ("w", "create table iso_new2(k int references iso_new)"), ("r", "begin"), ("r", most),
        ("s", "insert into iso_new2 values(751)"), ("r", "commit"), ("s", "insert into iso_new2 values(751)"), ("w", "drop table iso_new2")] + end


def bulk_rekeys():
    """An UPDATE of many rows that changes keys locks the rows and what they had
    and get in unique indexes together. Others wait for each as for any other,
    and it waits for theirs and looks at such a row again."""
    fill = ("create table iso_new(k int primary key, v int, note text); insert into iso_new select g, g, 'x' from generate_series(1,3000) g; "
        "create index iso_new_v on iso_new(v)")
    look = "select count(*),sum(k),sum(v),max(note) from iso_new"
    near = "select k,v,note from iso_new where v between 748 and 752 or v between 5748 and 5752 or v>=9000 or k between 5750 and 5752 order by k,v"
    end = [("w", look), ("w", near), ("w", "drop table iso_new")]
    plain, keys = "update iso_new set v=v+5000 where v<=3000", "update iso_new set k=k+5000 where k<=3000"
    ones = {"value": "update iso_new set v=v+9000 where k=751", "text": "update iso_new set note='y' where k=751",
            "key": "update iso_new set k=9000 where k=751", "gone": "delete from iso_new where k=751",
            "locked": "select k from iso_new where k=751 for update", "shared": "select k from iso_new where k=751 for key share",
            "again": "delete from iso_new where k=751; insert into iso_new values(751,9000,'z')",
            "taken": "insert into iso_new values(5751,9000,'z')", "old": "insert into iso_new values(751,9000,'z') on conflict do nothing",
            "upsert": "insert into iso_new values(751,9000,'z') on conflict(k) do update set v=9000",
            "many": "update iso_new set v=v+7000 where k between 700 and 760", "all": plain, "keys": keys}
    free = {"new": "insert into iso_new values(20000,20000,'z')", "seen": "select count(*),max(v),max(k) from iso_new",
            "skip": "select count(*),min(k) from (select k from iso_new for update skip locked) x"}
    later = {"value": "update iso_new set v=9000 where k=2001", "key": "update iso_new set k=9000 where k=2001", "gone": "delete from iso_new where k=2001",
             "taken": "insert into iso_new values(7001,9000,'z')", "again": "update iso_new set v=v+1 where k=751"}
    for label, level in (("rc", "begin"), ("rr", RR)):
        start = [("w", fill), ("r", level), ("s", level), ("s", "select count(*) from iso_new")]
        for decision in ("commit", "rollback"):
            for way, many in (("plain", plain), ("keys", keys)):
                for name, first in ones.items():
                    # These have nothing to do with each other.
                    apart = way == "plain" and name in ("taken", "shared", "old")
                    if not apart and name != "old":
                        yield f"bulk-rekey/{way}/then/{name}/{label}/{decision}", start + [
                            ("r", first), ("s", "@wait " + many), ("r", decision), ("s", "@drain"), ("s", "commit")] + end
                    if not apart and name != {"plain": "all"}.get(way, way):
                        yield f"bulk-rekey/{way}/first/{name}/{label}/{decision}", start + [
                            ("r", many), ("s", "@wait " + first), ("r", decision), ("s", "@drain"), ("s", "commit")] + end
                # Whoever has the row that it waits for still gets those behind it.
                for name, sql in later.items():
                    yield f"bulk-rekey/{way}/later/{name}/{label}/{decision}", start + [("r", "update iso_new set note='y' where k=751"), ("s", "@wait " + many),
                        ("r", sql), ("r", decision), ("s", "@drain"), ("s", "commit")] + end
                for name, sql in free.items():
                    yield f"bulk-rekey/{way}/beside/{name}/{label}/{decision}", start + [("r", many), ("s", sql), ("s", "commit"), ("r", decision)] + end
                yield f"bulk-rekey/{way}/savepoint/{label}/{decision}", start + [("r", "update iso_new set v=v where k=1"), ("r", "savepoint a"), ("r", many),
                    ("r", "rollback to a"), ("s", "update iso_new set k=9000,v=9000 where k=751"), ("s", "@wait delete from iso_new where k=1"),
                    ("r", decision), ("s", "@drain"), ("s", "commit")] + end
                yield f"bulk-rekey/{way}/given-back/{label}/{decision}", start + [("r", "savepoint a"), ("r", many),
                    ("s", "@wait delete from iso_new where k=751"), ("r", "rollback to a"), ("s", "@drain"), ("s", decision), ("r", many), ("r", "commit")] + end
            # A key that was given up and not taken again.
            yield f"bulk-rekey/keys/up/{label}/{decision}", start + [("r", keys), ("s", "@wait insert into iso_new values(752,9000,'z')"),
                ("r", decision), ("s", "@drain"), ("s", "commit")] + end
        yield f"bulk-rekey/deadlock/{label}", start + [("r", "update iso_new set v=v+5000 where k<=1500"), ("s", "update iso_new set v=v+5000 where k>1500"),
            ("r", "@wait update iso_new set v=v+5000 where k>1500"), ("s", "update iso_new set v=v+5000 where k<=1500"), ("s", "rollback"), ("r", "@drain"),
            ("r", "commit")] + end


def temporaries():
    """Temporary objects are the session's own: at no isolation level do they
    keep others from writing, and no commit of another gets in their way."""
    other = ("w", "update iso_pair set v=v+1 where k=1")
    # Another session's definition makes the open transaction look again.
    define = [("w", "create table iso_made(a int)"), ("w", "drop table iso_made")]
    steps = ["create temp table iso_t(k serial primary key, v int unique, t text default 'd')",
        "insert into iso_t(v) values(10),(20),(30) returning k,v,t",
        "create temp table iso_u on commit drop as select k,v from iso_pair order by k",
        "create index iso_ti on iso_t(t)", "alter table iso_t add column w int default 7",
        "create temp view iso_tv as select k,w from iso_t", "create temp sequence iso_ts start 5",
        "select nextval('iso_ts'),(select count(*) from iso_tv),(select count(*) from iso_u)",
        "truncate iso_t restart identity", "insert into iso_t(v) values(1) returning *", "analyze iso_t",
        "alter table iso_t rename to iso_t2", "drop view iso_tv", "alter table iso_t2 drop column t",
        "select * from iso_t2", "select v from iso_pair where k=1"]
    names = "select relname from pg_class where relname like 'iso\\_t%' or relname='iso_u' order by 1"
    for label, level in (("rc", "begin"), ("rr", RR), ("ser", "begin isolation level serializable")):
        for decision in ("commit", "rollback"):
            yield f"temporary/all/{label}/{decision}", [("r", level), ("r", PAIR), *define,
                *(x for n, q in enumerate(steps) for x in (("r", q), *(define if n % 4 == 1 else [other]))),
                ("r", decision), ("r", names), ("r", "discard temp"), ("r", names), ("w", PAIR)]
        # First in its transaction, beside one that holds a row and one that defines.
        for name, first in (("table", "create temp table iso_t(a int)"), ("as", "create temp table iso_t as select 1 a"),
                            ("sequence", "create temp sequence iso_t"), ("view", "create temp view iso_t as select 1 a")):
            yield f"temporary/first/{name}/{label}", [("s", "begin"), ("s", "create table iso_made(a int)"),
                ("s", "update iso_pair set v=0 where k=2"), ("r", level), ("r", first), ("w", "insert into iso_pair values(5,1,'w')"),
                ("s", "commit"), ("r", "select count(*) from iso_pair"), ("r", "commit"), ("r", "select 1 from iso_t"),
                ("w", "drop table iso_made"), ("w", PAIR)]
        # What a savepoint takes back, and what an error does.
        yield f"temporary/savepoint/{label}", [("r", level), ("r", PAIR), other, ("r", "create temp table iso_t(a int primary key)"),
            ("r", "insert into iso_t values(1)"), ("r", "savepoint x"), ("r", "alter table iso_t add b int"), *define,
            ("r", "create temp table iso_u(a int references iso_t)"), ("r", "drop table iso_t"), ("r", "rollback to x"),
            ("r", "drop table iso_t cascade"), ("r", "rollback to x"), other, ("r", "select * from iso_t"), ("r", "commit"),
            ("r", "insert into iso_t values(1)"), ("r", "table iso_t"), ("w", PAIR)]
        # A routine that keeps its rows in a temporary table.
        yield f"temporary/routine/{label}", [("r", level), ("r", PAIR), other,
            ("r", "do $$ begin create temp table iso_t on commit drop as select 1 a; insert into iso_t values(2); "
                  "update iso_pair set v=(select sum(a) from iso_t) where k=2; drop table iso_t; "
                  "create temp table iso_t(b int); insert into iso_t values(9); end $$"),
            other, ("w", "insert into iso_pair values(6,6,'w')"), ("r", "select * from iso_t"), ("r", "commit"), ("r", "table iso_t"), ("w", PAIR)]
        # The schema says that it is temporary; owners and indexes are the session's too.
        yield f"temporary/more/{label}", [("r", level), ("r", PAIR), other, ("r", "create table pg_temp.iso_t(a int primary key)"),
            ("r", "insert into iso_t values(2),(1)"), ("r", "create view pg_temp.iso_tv as select a from iso_t"),
            ("r", "create sequence pg_temp.iso_ts"), other, ("r", "alter table iso_t owner to current_user"),
            ("r", "reindex table iso_t"), ("r", "reindex index iso_t_pkey"), ("r", "cluster iso_t using iso_t_pkey"), other,
            ("r", "select relname, relpersistence from pg_class where relname like 'iso\\_t%' order by 1"),
            ("r", "select a from iso_tv order by a"), ("r", "commit"), ("r", "drop table iso_t cascade"), ("w", PAIR)]
    # A permanent table that a temporary one's transaction changes too.
    yield "temporary/mixed", [("r", "begin"), ("r", "create temp table iso_t(a int)"), ("r", "create table iso_made(a int)"),
        other, ("r", "insert into iso_made values(1)"), ("r", "insert into iso_t select * from iso_made"), other,
        ("r", "commit"), ("w", "table iso_made"), ("r", "table iso_t"), ("w", "drop table iso_made")]
    # Dropping what a stored function uses changes that function.
    yield "temporary/cascade", [("r", "create temp table iso_t(a int)"),
        ("r", "create function iso_tf() returns bigint begin atomic select count(*) from iso_t; end"), ("r", "begin"),
        ("r", "drop table iso_t"), ("r", "rollback"), ("r", "begin"), ("r", "drop table iso_t cascade"),
        ("r", "commit"), ("w", "select count(*) from pg_proc where proname='iso_tf'")]


def layers():
    """Writes through a view, to a partitioned table and to a table with a
    trigger wait for the row below, and then see its newest version."""
    for name, column, table in (("iso_view", "amount", "iso_a"), ("iso_over", "v", "iso_part"),
                                ("iso_part", "v", "iso_part"), ("iso_trig", "v", "iso_trig")):
        look = f"select k,v from {table} order by k"
        add = f"update {name} set {column}={column}+1 where k=1 returning {column}"
        seconds = [("update", add), ("filter", f"delete from {name} where {column}=40 returning k"),
                   ("delete", f"delete from {name} where k=1"),
                   ("join", f"update {name} set {column}={name}.{column}+b.v from iso_b b where {name}.k=b.k returning {name}.{column}"),
                   ("merge", f"merge into {name} t using (values(1,2)) s(k,v) on t.k=s.k when matched then update set {column}=t.{column}+s.v")]
        firsts = [("update", add), ("away", f"update {table} set v=500 where k=1"), ("delete", f"delete from {table} where k=1")]
        for label, level in (("rc", "begin"), ("rr", RR)):
            for decision in ("commit", "rollback"):
                for kind, first in firsts:
                    for what, second in seconds:
                        if kind != "update" and what not in ("update", "merge"):
                            continue
                        yield f"layer/{name}/{label}/{kind}/{what}/{decision}", [("r", level), ("s", level), ("s", look),
                            ("r", first), ("s", "@wait " + second), ("r", decision), ("s", "@drain"),
                            ("s", "commit"), ("w", look)]


def fires():
    """Statements that fire triggers run beside each other, and each
    statement of a VOLATILE trigger function sees the newest commits."""
    log = "select * from iso_log order by k,op,by"
    changes = {"insert": "insert into iso_fire values (%d,7)", "update": "update iso_fire set v=v+1 where k=%d",
               "delete": "delete from iso_fire where k=%d",
               "upsert": "insert into iso_fire values (%d,7) on conflict (k) do update set v=iso_fire.v+100"}
    for label, level in (("rc", "begin"), ("rr", RR)):
        for name, change in changes.items():
            first, second = (change % 5, change % 6) if name == "insert" else (change % 1, change % 2)
            for decision in ("commit", "rollback"):
                yield f"fire/{label}/{name}/beside/{decision}", [("r", level), ("s", level), ("r", first), ("s", second),
                    ("w", "update iso_a set v=41 where k=1"), ("r", decision), ("s", "commit"), ("w", log)]
            yield f"fire/{label}/{name}/newest", [("s", "begin"), ("s", "select pg_advisory_xact_lock(4243,1)"),
                ("r", level), ("r", "@wait " + first), ("s", "update iso_a set v=42 where k=1"), ("s", "commit"), ("r", "@drain"),
                ("r", log), ("w", "update iso_a set v=43 where k=1"), ("r", "commit"), ("w", log)]
            yield f"fire/{label}/{name}/same", [("r", level), ("s", level), ("s", log), ("r", first), ("s", "@wait " + first),
                ("r", "commit"), ("s", "@drain"), ("s", "commit"), ("w", log), ("w", "select * from iso_fire order by k")]


def finishes():
    """Deferred triggers fire at the commit, with the snapshot and the locks
    that a last statement would have."""
    log = "select k,op,by,calm,v from iso_log order by k,op,by"
    look = "select v from iso_a where k=1"
    levels = {"rc": "begin", "rr": RR, "sr": "begin isolation level serializable"}
    for label, level in levels.items():
        for kind, v in (("reads", 0), ("writes", 5)):
            first, second = f"insert into iso_end values (5,{v})", f"insert into iso_end values (6,{v})"
            yield f"finish/{label}/{kind}/newest", [("r", level), ("r", look), ("r", first),
                ("w", "update iso_a set v=41 where k=1"), ("r", "commit"), ("w", log), ("w", look)]
            yield f"finish/{label}/{kind}/during", [("s", "begin"), ("s", "select pg_advisory_xact_lock(4243,1)"),
                ("r", level), ("r", first), ("r", "@wait commit"), ("s", "update iso_a set v=42 where k=1"), ("s", "commit"),
                ("r", "@drain"), ("w", log), ("w", look)]
            yield f"finish/{label}/{kind}/beside", [("r", level), ("s", level), ("r", first), ("s", second),
                ("r", log), ("s", log), ("r", "commit"), ("s", "commit"), ("w", log), ("w", look)]
        for decision in ("commit", "rollback"):
            yield f"finish/{label}/waits/{decision}", [("w", "begin"), ("w", "update iso_a set v=43 where k=1"),
                ("r", level), ("r", "insert into iso_end values (5,5)"), ("r", "@wait commit"), ("w", decision),
                ("r", "@drain"), ("w", log), ("w", look), ("w", "select * from iso_end")]
        yield f"finish/{label}/early", [("r", level), ("r", "insert into iso_end values (5,5)"),
            ("r", "set constraints iso_end immediate"), ("s", "@wait update iso_a set v=v+1 where k=1"), ("r", "commit"),
            ("s", "@drain"), ("w", log), ("w", look)]


def routines():
    """DO, CALL and a function called by itself write beside other writers,
    and each of their statements sees the newest commits."""
    log = "select k,op,calm,v from iso_log order by k,op,calm"
    ways = {"do": "do $$ begin perform iso_add(%d,1); end $$", "call": "call iso_step(%d,1)", "select": "select iso_add(%d,1)",
            "plain": "do $$ begin update iso_pair set v=v+1 where k=%d; end $$",
            "dynamic": "do $$ begin execute 'update iso_pair set v=v+1 where k='||%d; end $$"}
    for label, level in (("rc", "begin"), ("rr", RR)):
        for name, way in ways.items():
            first, second = way % 1, way % 2
            for decision in ("commit", "rollback"):
                yield f"routine/{label}/{name}/beside/{decision}", [("r", level), ("s", level), ("r", first), ("s", second),
                    ("w", "update iso_a set v=41 where k=1"), ("r", decision), ("s", "commit"), ("w", log), ("w", PAIR)]
                yield f"routine/{label}/{name}/same/{decision}", [("r", level), ("s", level), ("s", PAIR), ("r", first),
                    ("s", "@wait " + first), ("r", decision), ("s", "@drain"), ("s", "commit"), ("w", log), ("w", PAIR)]
            if name in ("do", "call", "select"):
                yield f"routine/{label}/{name}/newest", [("s", "begin"), ("s", "select pg_advisory_xact_lock(4243,1)"),
                    ("r", level), ("r", "@wait " + first), ("s", "update iso_a set v=42 where k=1"), ("s", "commit"),
                    ("r", "@drain"), ("r", log), ("w", "update iso_a set v=43 where k=1"), ("r", "commit"), ("w", log)]
    # Outside of a block, while another session keeps its transaction open.
    for name, way in ways.items():
        yield f"routine/alone/{name}", [("r", "begin"), ("r", way % 1), ("s", way % 2), ("w", "update iso_a set v=41 where k=1"),
            ("r", "commit"), ("w", log), ("w", PAIR)]
    lock, unlock = "pg_advisory_lock(4242,1)", "select pg_advisory_unlock(4242,1)"
    yield "routine/advisory", [("r", "select " + lock), ("s", f"@wait do $$ begin perform {lock}; perform iso_add(2,1); end $$"),
        ("r", way % 1), ("w", "update iso_a set v=42 where k=1"), ("r", unlock), ("s", "@drain"), ("s", unlock), ("s", unlock),
        ("w", log), ("w", PAIR)]
    # What only shows at run time to need more is run again, once in effect.
    yield "routine/again", [("r", "select " + lock), ("r", f"do $$ begin perform {lock}; update iso_pair set v=v+1 where k=1; "
        "execute 'cre'||'ate table iso_new(a int)'; end $$"), ("r", unlock), ("r", unlock), ("r", unlock),
        ("r", "drop table iso_new"), ("w", PAIR)]
    yield "routine/again-caught", [("r", "do $$ begin update iso_pair set v=v+1 where k=1; "
        "begin execute 'cre'||'ate table iso_new(a int)'; exception when others then raise notice 'caught'; end; end $$"),
        ("r", "select a from iso_new"), ("r", "drop table iso_new"), ("w", PAIR)]
    # Its transaction ends in the middle, and nobody else is held up.
    yield "routine/ends", [("s", "begin"), ("s", way % 2), ("s", "commit"),
        ("r", "do $$ begin for i in 1..3 loop perform iso_add(1,1); commit; end loop; end $$"), ("w", log), ("w", PAIR)]
    level = "begin isolation level serializable"
    skew = "do $$ begin update %s set v=(select sum(v) from %s) where k=1; end $$"
    yield "routine/serializable/skew", [("r", level), ("s", level), ("r", skew % ("iso_a", "iso_b")), ("s", skew % ("iso_b", "iso_a")),
        ("r", "commit"), ("s", "commit"), ("w", "select v from iso_a union all select v from iso_b")]
    yield "routine/serializable/apart", [("r", level), ("s", level), ("r", skew % ("iso_a", "iso_a")), ("s", skew % ("iso_b", "iso_b")),
        ("r", "commit"), ("s", "commit"), ("w", "select v from iso_a union all select v from iso_b")]


def cascades():
    """Referential actions wait for the rows they change, and then see
    whether they still refer to the key."""
    look = ("select 'c',id,k,v from iso_cascade union all select 'n',id,k,v from iso_null "
            "union all select 'p',k,k,v from iso_parent order by 1,2")
    actions = {"delete": "delete from iso_parent where k=1", "update": "update iso_parent set k=9 where k=1"}
    for label, level in (("rc", "begin"), ("rr", RR)):
        for name, action in actions.items():
            for decision in ("commit", "rollback"):
                other = action.replace("k=1", "k=2").replace("k=9", "k=8")
                yield f"cascade/{label}/{name}/beside/{decision}", [("r", level), ("s", level), ("r", action), ("s", other),
                    ("s", "commit"), ("r", decision), ("w", look), ("w", "select * from iso_log order by k,op")]
                for table in ("iso_cascade", "iso_null"):
                    children = {"changed": f"update {table} set v=v+1 where id=1", "moved": f"update {table} set k=3 where id=1",
                                "gone": f"delete from {table} where id=1", "added": f"insert into {table} values (7,1,70)",
                                "locked": f"select v from {table} where id=1 for update"}
                    for kind, child in children.items():
                        yield f"cascade/{label}/{name}/{table}/{kind}/{decision}", [("r", level), ("s", level), ("r", look),
                            ("s", child), ("r", "@wait " + action), ("s", decision), ("r", "@drain"), ("r", "commit"), ("w", look)]
                    yield f"cascade/{label}/{name}/{table}/child_waits/{decision}", [("r", level), ("s", level), ("s", look),
                        ("r", action), ("s", "@wait " + children["changed"]), ("r", decision), ("s", "@drain"),
                        ("s", "commit"), ("w", look)]
        yield f"cascade/{label}/moved_in", [("r", level), ("r", look), ("s", "update iso_cascade set k=1 where id=2"),
            ("r", actions["delete"]), ("r", "commit"), ("w", look)]


def xids():
    """A transaction ID is assigned at the first write, or by txid_current()."""
    assigned = "select txid_current_if_assigned() is not null"
    have = "select count(*) from pg_stat_activity where backend_xid is not null"
    yield "xid/first_write", [("r", "begin"), ("r", assigned), ("r", PAIR), ("r", assigned),
        ("w", "begin"), ("w", "update iso_pair set v=v+1 where k=1"), ("w", assigned), ("s", have),
        ("r", "insert into iso_pair values(5,5,'x')"), ("r", assigned), ("s", have),
        ("r", "select txid_current() = txid_current_if_assigned()"),
        ("r", "select pg_current_xact_id()::text = txid_current()::text"),
        ("w", "rollback"), ("r", "commit"), ("s", have), ("r", assigned)]
    yield "xid/explicit", [("r", "begin"), ("r", "select txid_current() > 0"), ("r", assigned),
        ("s", have), ("r", "rollback"), ("r", "select txid_current_if_assigned()"),
        ("r", "begin"), ("r", "select k from iso_pair where k=1 for share"), ("r", assigned), ("r", "rollback")]
    # Switching to serialized execution (here for DDL) keeps the ID.
    mine = "select backend_xid::text = (select x::text from iso_x) from pg_stat_activity where pid = pg_backend_pid()"
    yield "xid/fallback", [("r", "begin"), ("r", "select txid_current() > 0"),
        ("r", "create temp table iso_x as select txid_current() as x"),
        ("r", "select x = txid_current_if_assigned() from iso_x"), ("r", mine),
        ("r", "select x = txid_current() from iso_x"), ("r", "rollback")]
    # An outbox: a reader may only move past transactions that have finished.
    put = "insert into iso_box(n) values ({})"
    box = ("select n, pg_visible_in_snapshot(x, pg_current_snapshot()), x < pg_snapshot_xmin(pg_current_snapshot()), "
           "pg_xact_status(x) from iso_box order by n")
    listed = "select count(*) from pg_snapshot_xip(pg_current_snapshot())"
    note = ("insert into iso_box select 9, backend_xid::text::xid8 from pg_stat_activity "
            "where backend_xid is not null and pid <> pg_backend_pid()")
    yield "snapshot/outbox", [("w", "begin"), ("w", put.format(1)), ("s", put.format(2)), ("r", box), ("r", listed),
        ("w", box), ("w", "commit"), ("r", box), ("r", listed)]
    yield "snapshot/rollback", [("w", "begin"), ("w", put.format(1)), ("s", note), ("r", box), ("w", "rollback"), ("r", box)]
    yield "snapshot/repeatable", [("r", RR), ("r", box), ("w", "begin"), ("w", put.format(1)), ("s", put.format(2)),
        ("w", "commit"), ("r", box), ("r", listed), ("r", "commit"), ("r", box)]
    yield "snapshot/repeatable_open", [("w", "begin"), ("w", put.format(1)), ("s", put.format(2)), ("r", RR), ("r", box),
        ("w", "commit"), ("r", box), ("r", listed), ("r", "commit"), ("r", box)]
    yield "snapshot/ddl", [("w", "begin"), ("w", put.format(1)), ("w", "create table iso_x(a int)"), ("s", put.format(2)),
        ("r", box), ("w", box), ("w", "commit"), ("r", box), ("s", "drop table iso_x")]
    yield from dumps()
    yield from exports()
    yield "snapshot/failed", [("w", "begin"), ("w", put.format(1)), ("s", note), ("w", "select 1/0"), ("r", box),
        ("w", "commit"), ("r", box)]


def dumps():
    """COPY ... TO reads its snapshot beside writers, as pg_dump needs."""
    change, other = ("update iso_pair set v=v+1 where k=%d" % k for k in (1, 2))
    table, query = "@copy-to copy iso_pair(k,v) to stdout", "@copy-to copy (select sum(v) from iso_pair) to stdout"
    yield "dump/repeatable", [("r", RR + " read only"), ("r", table), ("w", change), ("r", table), ("w", "begin"), ("w", other),
        ("r", query), ("s", table), ("w", "commit"), ("r", table), ("r", "commit"), ("r", table)]
    yield "dump/committed", [("w", "begin"), ("w", change), ("r", "begin"), ("r", table), ("s", other), ("r", table), ("w", table),
        ("w", "commit"), ("r", query), ("r", "commit")]
    yield "dump/writer", [("r", RR), ("r", change), ("w", other), ("r", table), ("r", "commit"), ("r", table)]
    yield "dump/writes", [("w", "begin"), ("w", change), ("s", "begin"), ("s", table), ("w", "commit"),
        ("r", "@copy-to copy (update iso_pair set v=v+1 where k=2 returning k, v) to stdout"), ("s", table), ("s", "commit")]
    yield "dump/serializable", [("r", "begin isolation level serializable"), ("s", "begin isolation level serializable"), ("r", table),
        ("s", table), ("r", change), ("s", other), ("r", "commit"), ("s", "commit")]


def exports():
    """pg_export_snapshot() and SET TRANSACTION SNAPSHOT."""
    change, other = ("update iso_pair set v=v+1 where k=%d" % k for k in (1, 2))
    take, ser = "set transaction snapshot '@exported'", "begin isolation level serializable"
    yield "export/repeatable", [("r", RR), ("r", PAIR), ("w", change), ("r", "@export"), ("w", other), ("s", RR), ("s", take),
        ("s", PAIR), ("r", "commit"), ("w", change), ("s", PAIR), ("s", change), ("s", "rollback"), ("s", PAIR)]
    yield "export/committed", [("r", "begin"), ("r", "@export"), ("w", change), ("r", PAIR), ("s", RR + " read only"), ("s", take),
        ("s", PAIR), ("r", "commit"), ("s", PAIR), ("s", change), ("s", "rollback")]
    yield "export/writer", [("r", RR), ("r", change), ("r", "@export"), ("s", RR), ("s", take), ("s", PAIR), ("r", "commit"),
        ("s", PAIR), ("s", other), ("s", "commit"), ("r", PAIR)]
    yield "export/ended", [("r", "begin"), ("r", "@export"), ("s", RR), ("s", take), ("r", "commit"), ("w", change), ("w", RR),
        ("w", take), ("w", "rollback"), ("s", PAIR), ("s", "commit")]
    yield "export/several", [("r", "begin"), ("r", "@export"), ("s", RR), ("s", take), ("w", change), ("r", "@export"), ("w", RR),
        ("w", take), ("s", PAIR), ("w", PAIR), ("s", "@export"), ("s", "commit"), ("r", "rollback"), ("w", PAIR), ("w", "commit")]
    yield "export/definitions", [("r", RR), ("r", PAIR), ("r", "@export"), ("w", "create table iso_new(a int)"), ("s", RR), ("s", take),
        ("s", PAIR), ("r", "commit"), ("s", BALANCE), ("w", "drop table iso_new"), ("s", PAIR), ("s", other), ("s", "rollback")]
    yield "export/late", [("r", "begin"), ("r", "@export"), ("s", RR), ("s", PAIR), ("s", "savepoint a"), ("w", RR), ("w", "savepoint a"),
        ("r", "commit"), ("s", "rollback"), ("w", "rollback")]
    yield "export/serializable", [("r", ser), ("r", PAIR), ("r", "@export"), ("s", ser), ("s", take), ("s", PAIR), ("r", change),
        ("s", other), ("r", "commit"), ("s", "commit"), ("w", PAIR)]
    yield "export/levels", [("r", RR), ("r", "@export"), ("s", ser), ("s", take), ("s", "rollback"), ("r", "commit"),
        ("r", ser + " read only"), ("r", "@export"), ("s", ser), ("s", take), ("s", "rollback"),
        ("s", ser + " read only"), ("s", take), ("w", change), ("s", PAIR), ("r", "commit"), ("s", "commit")]
    yield "export/both", [("r", RR), ("r", "@export"), ("w", change), ("s", RR), ("s", take), ("r", change), ("s", change),
        ("r", "rollback"), ("s", "rollback"), ("w", PAIR)]


def waits():
    """Row waiters: the first holds the tuple lock and waits on the
    holder's ID; later ones queue on the tuple lock."""
    change = "update iso_pair set v=v+1 where k=1"
    events = "select wait_event_type,wait_event from pg_stat_activity where wait_event_type='Lock' order by wait_event"
    table = ("select locktype,mode,granted,count(*) from pg_locks where locktype in ('tuple','transactionid') "
             "group by 1,2,3 order by 1,2,3")
    by = ("select wait_event,cardinality(pg_blocking_pids(a.pid)),exists(select 1 from pg_stat_activity b "
          "where b.pid=any(pg_blocking_pids(a.pid)) and b.wait_event_type='Lock') "
          "from pg_stat_activity a where wait_event_type='Lock' order by 1")
    yield "wait/row", [("r", "begin"), ("r", change), ("s", "begin"), ("s", "@wait " + change),
        ("w", "begin"), ("w", "@wait " + change), ("m", events), ("m", by), ("m", table),
        ("r", "rollback"), ("s", "@drain"), ("m", events), ("m", table), ("s", "commit"), ("w", "@drain"),
        ("w", "commit"), ("m", table)]
    ins = "insert into iso_pair values(5,1,'x')"
    yield "wait/key", [("r", "begin"), ("r", ins), ("s", "@wait " + ins), ("m", events), ("m", by), ("m", table),
        ("r", "commit"), ("s", "@drain")]
    yield "wait/share", [("r", "begin"), ("r", "select k from iso_pair where k=1 for share"),
        ("s", "begin"), ("s", "@wait " + change), ("m", events), ("m", table),
        ("r", "commit"), ("s", "@drain"), ("s", "rollback")]


def advisory():
    """Advisory locks: waiting never holds up writers or the holder, and
    deadlocks are found across advisory, row and table locks."""
    lock = "select pg_advisory_lock(4242,1)"
    xact = "select pg_advisory_xact_lock(4242,1)"
    unlock = "select pg_advisory_unlock(4242,1)"
    events = ("select wait_event_type,wait_event,state from pg_stat_activity where wait_event_type='Lock' "
              "and datname=current_database()")
    table = ("select classid,objid,objsubid,mode,granted from pg_locks where locktype='advisory' "
             "and database=(select oid from pg_database where datname=current_database()) order by 1,2,3,4,5")
    write = "update iso_pair set v=v+0 where k=2"
    patient, quick = "set deadlock_timeout='10s'", "set deadlock_timeout='100ms'"
    yield "advisory/wait", [("r", lock), ("s", "@wait " + lock), ("m", events), ("m", table),
        ("r", unlock), ("s", "@drain"), ("m", table), ("s", unlock), ("s", unlock)]
    yield "advisory/writer_waits", [("w", "begin"), ("w", "update iso_pair set v=v+0 where k=1"), ("r", lock),
        ("w", "@wait " + xact), ("r", write), ("s", write), ("s", "insert into iso_pair values(5,0,'x')"),
        ("r", unlock), ("w", "@drain"), ("s", "select pg_try_advisory_lock(4242,1)"), ("w", "commit"),
        ("s", "select pg_try_advisory_lock(4242,1)")]
    yield "advisory/holder_ddl", [("r", lock), ("s", "@wait " + lock), ("r", "create table iso_adv(a int)"),
        ("r", "drop table iso_adv"), ("r", unlock), ("s", "@drain")]
    yield "advisory/shared", [("r", "select pg_advisory_lock_shared(4242,1)"),
        ("s", "select pg_advisory_lock_shared(4242,1)"), ("w", "@wait " + lock),
        ("m", "select pg_try_advisory_lock_shared(4242,1)"), ("m", table),
        ("r", "select pg_advisory_unlock_shared(4242,1)"), ("s", "select pg_advisory_unlock_shared(4242,1)"),
        ("w", "@drain"), ("m", table)]
    yield "advisory/timeouts", [("r", lock), ("s", "set lock_timeout='20ms'"), ("s", lock),
        ("s", "set lock_timeout=0"), ("s", "set statement_timeout='20ms'"), ("s", xact), ("m", table)]
    yield "advisory/disconnect", [("r", "begin"), ("r", lock), ("r", "select pg_advisory_xact_lock(4242,2)"),
        ("s", "@wait " + lock), ("r", "@disconnect"), ("s", "@drain"),
        ("s", "select pg_try_advisory_lock(4242,2)")]
    yield "deadlock/advisory", [("r", patient), ("s", quick), ("r", "begin"), ("s", "begin"), ("r", xact),
        ("s", "select pg_advisory_xact_lock(4242,2)"), ("r", "@wait select pg_advisory_xact_lock(4242,2)"),
        ("s", xact), ("r", "@drain"), ("s", "rollback"), ("r", "commit"), ("m", table)]
    yield "deadlock/row", [("r", patient), ("s", quick), ("r", "begin"), ("s", "begin"),
        ("r", "update iso_pair set v=v+1 where k=1"), ("s", xact), ("r", "@wait " + xact),
        ("s", "update iso_pair set v=v+1 where k=1"), ("r", "@drain"), ("s", "rollback"), ("r", "rollback")]
    yield "deadlock/table", [("r", patient), ("s", quick), ("r", lock), ("r", "begin"), ("s", "begin"),
        ("s", "lock table iso_a"), ("r", "@wait lock table iso_a"), ("s", xact), ("r", "@drain"),
        ("s", "rollback"), ("r", "rollback"), ("r", unlock)]


def notifications():
    """LISTEN and NOTIFY between sessions. "@notification" reads what an idle
    session is sent without asking."""
    listen = "listen iso"
    got = "@notification"
    yield "notify/commit_order", [("r", listen), ("s", "begin"), ("s", "notify iso,'s'"), ("w", "begin"),
        ("w", "notify iso,'w'"), ("w", "commit"), ("r", got), ("s", "commit"), ("r", got)]
    yield "notify/visible", [("r", listen), ("w", "begin"), ("w", "update iso_pair set v=41 where k=1"),
        ("w", "notify iso,'changed'"), ("r", "select v from iso_pair where k=1"), ("w", "commit"), ("r", got),
        ("r", "select v from iso_pair where k=1")]
    yield "notify/rollback", [("r", listen), ("s", "begin"), ("s", "notify iso,'undone'"), ("s", "rollback"),
        ("s", "begin"), ("s", "notify iso,'kept'"), ("s", "savepoint x"), ("s", "notify iso,'undone'"),
        ("s", "rollback to x"), ("s", "commit"), ("r", got), ("s", "notify iso,'last'"), ("r", got)]
    yield "notify/in_block", [("r", listen), ("r", "begin"), ("s", "notify iso,'one'"),
        ("s", "notify iso,'two'"), ("r", "select 1"), ("r", "commit"), ("r", "select 1")]
    yield "notify/failed_block", [("r", listen), ("r", "begin"), ("s", "notify iso,'one'"), ("r", "select 1/0"),
        ("r", "select 1"), ("r", "rollback")]
    yield "notify/unlisten", [("r", listen), ("r", "begin"), ("s", "notify iso,'dropped'"), ("r", "unlisten *"),
        ("r", "commit"), ("s", "notify iso,'unheard'"), ("r", "select 1")]
    yield "notify/all_listeners", [("r", listen), ("s", listen), ("w", "listen other"),
        ("s", "notify iso,'mine'"), ("r", got), ("w", "select 1")]
    yield "notify/late_listener", [("r", "begin"), ("r", listen), ("s", "notify iso,'early'"), ("r", "commit"),
        ("s", "notify iso,'late'"), ("r", got)]
    yield "notify/waiting", [("r", listen), ("r", "begin"), ("s", "begin"),
        ("s", "update iso_pair set v=v+0 where k=1"), ("r", "@wait update iso_pair set v=v+0 where k=1"),
        ("w", "notify iso,'while waiting'"), ("s", "commit"), ("r", "@drain"), ("r", "commit")]


def copy_in(conn, sql):
    """Send COPY FROM and read up to the server's request for data."""
    conn._send(b"Q", sql.encode() + b"\x00")
    kind, r = conn._read_message()
    while kind == "N":
        kind, r = conn._read_message()
    assert kind == "G", (sql, kind)


def copy_out(conn, data):
    """Send the data and read the outcome, as `run` reports one."""
    conn._send(b"d", data.encode())
    conn._send(b"c", b"")
    rows = []
    while True:
        kind, r = conn._read_message()
        if kind == "Z":
            conn.status = r.byte().decode()
            return [conn.status, rows]
        if kind == "C":
            rows.append(r.cstring())
        elif kind == "E":
            code = pgclient._fields(r)["C"]
            assert code in ("40001", "23505", "23503", "40P01", "25P02", "23P01"), code
            rows.append(code)


def copied(conn, sql):
    """Run COPY ... TO STDOUT and return its lines in order, or the code of the error."""
    conn._send(b"Q", sql.encode() + b"\0")
    rows = []
    while True:
        kind, r = conn._read_message()
        if kind == "Z":
            conn.status = r.byte().decode()
            return [conn.status, sorted(rows)]
        if kind == "d":
            rows.append(bytes(r.body).decode().rstrip("\n"))
        elif kind == "C":
            rows.append(r.cstring())
        elif kind == "E":
            rows.append(pgclient._fields(r)["C"])


# The snapshot that a session exported last.
exported = {"id": "00000001-00000001-1"}


def run(conn, sql):
    if sql.startswith("@keep "):
        return list(transcript(conn, [parse(sql[6:], "kept"), sync]))
    if sql.startswith("@key "):
        # In one piece, since only that gets the shorter way through the server.
        return list(transcript(conn, [together(bind([sql[5:].encode()], "kept"), portal, execute(), sync)]))
    if sql.startswith("@copy-begin "):
        copy_in(conn, sql[12:])
        return "copying"
    if sql.startswith("@copy-to "):
        return copied(conn, sql[9:])
    if sql.startswith("@copy-end "):
        return copy_out(conn, sql[10:])
    if sql.startswith("@copy "):
        statement, data = sql[6:].split("\n", 1)
        copy_in(conn, statement)
        return copy_out(conn, data)
    if sql == "@disconnect":
        conn.sock.close()
        return "closed"
    if sql in ("@open", "@resume"):
        frames = [parse(VISIBLE), bind(portal="p"), execute("p", 1)] if sql == "@open" else [execute("p")]
        result = list(transcript(conn, frames + [sync]))
        assert not any(line.startswith("E ") for line in result), result
        return result
    if sql == "@export":
        exported["id"] = conn.query("select pg_catalog.pg_export_snapshot()")[0].rows[0][0]
        return "exported"
    sql = sql.replace("@exported", exported["id"])
    if sql == "@notification":
        kind, r = conn._read_message()
        assert kind == "A", kind
        return [sender(conn, r.int32()), r.cstring(), r.cstring()]
    result = conn.query(sql)
    rows = []
    for r in result:
        if r.error and sql.startswith("create ") and r.error["C"] in ("23505", "42P07", "42710", "42P06", "42723") and "unique index" not in sql:
            # PostgreSQL reports the catalog's unique index when the other
            # definition came while it waited; rattleDB the usual error.
            rows.append("duplicate")
        elif r.error:
            assert r.error["C"] in ("40001", "22012", "55P03", "23505", "23502", "23503", "40P01",
                                    "21000", "55000", "25006", "25P02", "23P01", "57014",
                                    "42501", "XX000", "42601", "42703", "42P01", "42701", "42P07", "23514",
                                    "2BP01", "0A000", "42704", "42P17", "25001"), (sql, r.error)
            rows.append(r.error["C"])
        else:
            rows.append(r.rows if r.columns else r.tag)
    if sql == BALANCE:
        assert rows == [[["100"]]], rows
    heard = [[sender(conn, pid), channel, payload] for pid, channel, payload in result.notifications]
    return [result.status, rows] + ([heard] if heard else [])


def wait_until_blocked(watch, conn, statement):
    """Until the server shows the statement waiting for a lock, since a loaded
    machine can take long to get it there. A wait that pg_blocking_pids does
    not show is left the time it has had after two seconds."""
    time.sleep(.045)
    end = time.monotonic() + 2
    ask = f"select cardinality(pg_blocking_pids({conn.backend_pid})) > 0"
    watch.sock.settimeout(.5)
    while not statement.done() and time.monotonic() < end:
        try:
            if watch.query(ask)[0].rows == [["t"]]:
                return
        except pgclient.ProtocolError:
            # rattleDB makes even this question wait behind a request for the
            # whole database, so the statement has made one.
            return
        time.sleep(.005)


def sender(conn, pid):
    return "self" if pid == conn.backend_pid else "another"


LEFTOVERS = ("drop view if exists iso_new_v, iso_new", "drop table if exists iso_new, iso_new2 cascade",
             "drop table if exists iso_new_b, iso_new3", "drop function if exists iso_new_f() cascade", "drop function if exists iso_new_f(int)")


def play(connect, admin, steps, expected):
    """Run one schedule and return its results, which have to be `expected`."""
    if any(n == "x" for n, _ in steps):
        with connect("x") as other:
            run(other, "drop table if exists iso_small, iso_new, iso_kept; drop type if exists iso_mood; "
                       "create table iso_small(k int primary key, v int); insert into iso_small values (1,0)")
    run(admin, RESET)
    results = []
    with ExitStack() as stack:
        sessions = {n: stack.enter_context(connect(n)) for n in sorted(set("rsw") | {n for n, _ in steps})}
        pool = stack.enter_context(ThreadPoolExecutor(3))
        waits = {}
        for i, (n, sql) in enumerate(steps):
            try:
                if sql.startswith("@wait "):
                    with connect() as watch:
                        waits[n] = pool.submit(run, sessions[n], sql[6:])
                        wait_until_blocked(watch, sessions[n], waits[n])
                    assert not waits[n].done(), waits[n].result()
                    result = "blocked"
                elif sql == "@drain":
                    result = waits.pop(n).result(timeout=2)
                else:
                    result = run(sessions[n], sql)
                if expected is not None:
                    assert result == expected[i], (expected[i], result)
            except Exception as exc:
                raise AssertionError(i, n, sql, repr(exc)) from exc
            results.append(result)
    return results


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--port", type=int, required=True)
    parser.add_argument("--record", action="store_true")
    parser.add_argument("--database", default="rattledb")
    parser.add_argument("--only", default="", help="schedules whose name starts with this")
    parser.add_argument("--part", default="1/1", help="I/N: every Nth schedule from the Ith on, to run N parts side by side")
    parser.add_argument("--most", type=int, default=40, help="give up after so many failed schedules")
    args = parser.parse_args()
    part, parts = map(int, args.part.split("/"))
    if not 1 <= part <= parts or args.record and parts > 1:
        parser.error("--part is I/N with I from 1 to N, and only for checking")
    path = HERE / "expected.jsonl"
    expected = {} if args.record and not args.only else dict(json.loads(line) for line in path.read_text().splitlines())
    chosen = [s for s in schedules() if s[0].startswith(args.only)]
    # What was recorded is what there is, whichever part this is.
    assert args.record or sorted(name for name, _ in chosen) == sorted(n for n in expected if n.startswith(args.only))
    # Those of sequences go on from each other's values, so one part has them all.
    chosen = [s for i, s in enumerate(chosen) if (0 if s[0].startswith("seq/") else i) % parts == part - 1]
    actual, failed = {}, []
    # Session x works in a database of its own.
    other = args.database + "_x"
    connect = lambda name="": pgclient.connect("127.0.0.1", args.port, database=other if name == "x" else args.database, timeout=3)
    apart = any(n == "x" for _, steps in chosen for n, _ in steps)
    with connect() as admin:
        if apart:
            # DROP DATABASE waits for a checkpoint, which takes its time on a busy disk.
            admin.sock.settimeout(300)
            admin.timeout = 300
        version = admin.parameters["server_version"]
        if args.record and ("rattleDB" in version or not version.startswith("17.")):
            parser.error("record only on PostgreSQL 17")
        run(admin, SETUP)
        if apart:
            run(admin, f"create database {other}")
        try:
            for name, steps in chosen:
                try:
                    actual[name] = play(connect, admin, steps, None if args.record else expected.get(name))
                except AssertionError as exc:
                    # All of them in one round; what a schedule left behind goes.
                    failed.append((name, *exc.args))
                    print("FAIL", *failed[-1], flush=True)
                    if len(failed) == args.most:
                        break
                    for left in LEFTOVERS:
                        admin.query(left)
        finally:
            run(admin, CLEAN)
            if apart:
                run(admin, f"drop database {other}")
    if failed:
        sys.exit(f"{len(failed)} schedules failed, {len(actual)} passed")
    if args.record:
        if args.only:
            expected.update(actual)
            actual = {name: expected[name] for name, _ in schedules() if name in expected}
        path.write_text("".join(json.dumps(item, separators=(",", ":")) + "\n" for item in actual.items()),
                        encoding="utf8", newline="\n")
    else:
        assert actual == {name: expected[name] for name, _ in chosen}
    print(len(actual), "schedules", sum(map(len, actual.values())), "steps",
          "recorded" if args.record else "passed", version)


if __name__ == "__main__":
    main()
