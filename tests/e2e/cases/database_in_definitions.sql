-- The current database before schema.name in definitions, in function bodies and before a type.
-- setup
DROP SCHEMA IF EXISTS dd_s, dd_i CASCADE;
-- setup
DROP AGGREGATE IF EXISTS public.dd_ag(int);
-- setup
DROP PROCEDURE IF EXISTS public.dd_pr();
-- multi
create schema dd_s; create table dd_s.t(a int);
-- end
create function rattledb.dd_s.f(x int) returns int language sql as 'select $1';
create function dd_s.tf() returns trigger language plpgsql as 'begin return new; end';
create trigger tr before insert on rattledb.dd_s.t for each row execute function rattledb.dd_s.tf();
alter function rattledb.dd_s.f(int) immutable;
comment on function rattledb.dd_s.f(int) is 'x';
grant execute on function rattledb.dd_s.f(int) to public;
grant select on rattledb.dd_s.t to public;
create function dd_s.a() returns bigint language sql begin atomic select count(*) from rattledb.dd_s.t; insert into rattledb.dd_s.t values (rattledb.dd_s.f(3)); select count(*) from rattledb.dd_s.t; end;
select dd_s.a();
create function dd_s.b() returns bigint language sql return (select count(rattledb.dd_s.t.a) from rattledb.dd_s.t);
select dd_s.b();
create function dd_s.c() returns bigint language sql begin atomic select count(*) from other.dd_s.t; end;
create function other.dd_s.f(x int) returns int language sql as 'select $1';
drop trigger tr on rattledb.dd_s.t;
create domain rattledb.dd_s.d as int;
create type rattledb.dd_s.e as enum ('a');
create sequence rattledb.dd_s.s;
select 1::rattledb.dd_s.d;
create function dd_s.g(rattledb.dd_s.d) returns rattledb.dd_s.e language sql as 'select null::dd_s.e';
create view rattledb.dd_s.v as select * from rattledb.dd_s.t;
drop function rattledb.dd_s.f(int);
drop type rattledb.dd_s.e cascade;
drop schema dd_s cascade;
create aggregate rattledb.public.dd_ag(int) (sfunc = int4pl, stype = int);
drop aggregate rattledb.public.dd_ag(int);
create procedure rattledb.public.dd_pr() language sql as 'select 1';
call rattledb.public.dd_pr();
drop procedure rattledb.public.dd_pr();
-- Types of arguments and results, and other databases.
-- multi
create schema dd_i; create domain dd_i.d as int; create table dd_i.t(a int);
-- end
create function dd_i.g(rattledb.dd_i.d) returns rattledb.dd_i.d language sql as 'select $1';
create function dd_i.h(x rattledb.dd_i.d, y int default 1) returns table(a rattledb.dd_i.d) language sql as 'select $1';
create function other.dd_i.f(x int) returns int language sql as 'select $1';
drop function other.dd_i.f(int);
select a(t, 1) from dd_i.t;
select dd_i.g(1), dd_i.h(2);
drop function rattledb.dd_i.g(rattledb.dd_i.d);
create procedure rattledb.dd_i.p() language sql as 'select 1';
call rattledb.dd_i.p();
drop schema dd_i cascade;
-- Functions that name it in their text.
create schema dd_s;
create table dd_s.t(a int);
insert into dd_s.t values (1);
create function dd_s.f1() returns bigint language sql as 'select count(*) from rattledb.dd_s.t';
select dd_s.f1();
create function dd_s.f2() returns bigint language plpgsql as 'declare n bigint; begin select count(*) into n from rattledb.dd_s.t; update rattledb.dd_s.t set a = a + 1; return n; end';
select dd_s.f2();
create function dd_s.f3() returns bigint language sql begin atomic select count(*) from rattledb.dd_s.t; end;
select dd_s.f3();
select rattledb.dd_s.f3();
create function rattledb.dd_s.f4() returns int language sql as 'select 1';
drop schema dd_s cascade;
