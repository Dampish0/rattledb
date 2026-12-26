-- pg_describe_object and pg_identify_object: what an object is called.
create temp view on_b(c,o,s) as values (1247,25,0),(1247,1009,0),(1247,19,0),(1247,1114,0),(1247,2275,0),(1247,3910,0),(1247,114,0),(1247,18,0),(1255,1396,0),(1255,2108,0),(1255,2147,0),(1255,395,0),(2617,96,0),(2617,2590,0),(2617,484,0),(2616,1978,0),(2753,1976,0),(2601,403,0),(2612,12,0),(3456,100,0),(1213,1663,0),(1260,3373,0),(3600,3765,0),(3601,3722,0),(3764,3727,0),(3602,3748,0),(2615,2200,0),(2612,13,0),(2615,11,0),(1259,1259,0),(1259,1259,3),(1259,2610,0);
select c, o, s, pg_describe_object(c,o,s) from on_b order by 1,2,3;
select c, o, s, (pg_identify_object(c,o,s)).* from on_b order by 1,2,3;
create temp view on_m(c,o,s) as values (1247,99999999,0),(1255,99999999,0),(2606,99999999,0),(2617,99999999,0),(2616,99999999,0),(2753,99999999,0),(2615,99999999,0),(2604,99999999,0),(2612,99999999,0),(2605,99999999,0),(3456,99999999,0),(1260,99999999,0),(1262,99999999,0),(2620,99999999,0),(3079,99999999,0),(1259,99999999,0),(1259,99999999,2),(1259,1259,99),(2601,99999999,0),(3381,99999999,0),(3602,99999999,0),(3600,99999999,0),(3601,99999999,0),(3764,99999999,0),(1213,99999999,0),(3256,99999999,0),(2618,99999999,0),(3466,99999999,0),(2607,99999999,0);
select c, s, pg_describe_object(c,o,s), (pg_identify_object(c,o,s)).* from on_m order by 1,2;
drop view on_b;
drop view on_m;
select pg_describe_object(2605,oid,0), (pg_identify_object(2605,oid,0)).* from pg_cast where castsource = 20 and casttarget = 21;
select pg_describe_object(0,0,0);
select * from pg_identify_object(0,0,0);
select pg_describe_object(99999,1,0);
select * from pg_identify_object(99999,5,0);
select pg_describe_object(1249,1259,1);
select pg_describe_object(2608,1259,1);
select pg_describe_object(1261,1,0), pg_describe_object(2602,1,0), pg_describe_object(2603,1,0);
select pg_describe_object(null,1,0);
select * from pg_identify_object(null,1,0);

create schema on_s;
create type on_s.mood as enum('a');
create domain on_s.dd as int constraint pos check(value>0);
create table on_s."T b"(id serial primary key, v text default 'x', m on_s.mood, constraint ck check(id>0), unique(v));
create view on_s.vw as select 1 a;
create materialized view on_s.mv as select 1 a;
create index ix on on_s."T b"(m);
create function on_s.f(a int, b on_s.mood, c text[], out d int) returns int language sql as 'select 1';
create procedure on_s.p() language sql as 'select 1';
create aggregate on_s.ag(int)(sfunc=int4pl,stype=int);
create function on_s.tf() returns trigger language plpgsql as 'begin return null; end';
create trigger tg before insert on on_s."T b" for each row execute function on_s.tf();
create policy po on on_s."T b";
create rule ru as on delete to on_s."T b" do nothing;
create statistics on_s.st on id, v from on_s."T b";
create type on_s.co as (a int);
create function on_s.cf(on_s.mood) returns int language sql as 'select 1';
create cast (on_s.mood as int) with function on_s.cf(on_s.mood);
create view on_s.o(c,o,s) as
 select 1259::oid, oid, 0 from pg_class where relnamespace='on_s'::regnamespace and relkind <> 't' and relname <> 'o'
 union all select 1259, attrelid, attnum from pg_attribute where attrelid in ('on_s."T b"'::regclass,'on_s.vw'::regclass) and attnum>0
 union all select 1255, oid,0 from pg_proc where pronamespace='on_s'::regnamespace
 union all select 1247, oid,0 from pg_type where typnamespace='on_s'::regnamespace and typname not in ('o','_o')
 union all select 2606, oid,0 from pg_constraint where connamespace='on_s'::regnamespace
 union all select 2604, oid,0 from pg_attrdef where adrelid='on_s."T b"'::regclass
 union all select 2618, oid,0 from pg_rewrite where ev_class in ('on_s."T b"'::regclass,'on_s.vw'::regclass)
 union all select 2620, oid,0 from pg_trigger where tgrelid='on_s."T b"'::regclass
 union all select 3256, oid,0 from pg_policy where polrelid='on_s."T b"'::regclass
 union all select 3381, oid,0 from pg_statistic_ext where stxrelid='on_s."T b"'::regclass
 union all select 2615, 'on_s'::regnamespace::oid, 0
 union all select 2605, oid,0 from pg_cast where castsource='on_s.mood'::regtype;
select c, pg_describe_object(c,o,s), (pg_identify_object(c,o,s)).* from on_s.o order by c, pg_describe_object(c,o,s) collate "C";
set search_path = on_s;
select distinct pg_describe_object(c,o,s) collate "C" as text from o order by 1;
reset search_path;
drop cast (on_s.mood as int);
drop schema on_s cascade;
