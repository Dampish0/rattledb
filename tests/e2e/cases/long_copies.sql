-- Rows with long values that go from one table to another, or away.
create table src (id int, n int, t text, v varchar(5000), b bytea, k jsonb, j json);
insert into src select g, g % 5,
  case g % 6 when 0 then null when 1 then 'short ' || g when 2 then (select string_agg(md5((g * 1000 + i)::text), '') from generate_series(1, 100) i) else repeat('word ' || g || ' ', 600) end,
  case when g % 4 = 0 then null else repeat('v' || g, 900) end,
  case when g % 3 = 0 then '\x0102'::bytea else decode(repeat(lpad(to_hex(g), 4, '0'), 1500), 'hex') end,
  jsonb_build_object('g', g, 'list', repeat('x' || g, 1000)), ('{"a" : ' || g || ', "b":"' || repeat('json ', 700) || '"}')::json
  from generate_series(1, 40) g;
create view src_sum as select count(*), sum(length(t)) as t, md5(string_agg(t, ',' order by id)) as mt, md5(string_agg(v, ',' order by id)) as mv,
  md5(string_agg(b::text, ',' order by id)) as mb, md5(string_agg(k::text, ',' order by id)) as mk, md5(string_agg(j::text, ',' order by id)) as mj from src;
select * from src_sum;

-- whole copies
create table c1 (like src);
insert into c1 select * from src;
select count(*), sum(length(t)), md5(string_agg(t, ',' order by id)), md5(string_agg(v, ',' order by id)), md5(string_agg(b::text, ',' order by id)), md5(string_agg(k::text, ',' order by id)), md5(string_agg(j::text, ',' order by id)) from c1;
create table c2 as select * from src;
select count(*), sum(length(t)), md5(string_agg(t, ',' order by id)), md5(string_agg(v, ',' order by id)), md5(string_agg(b::text, ',' order by id)), md5(string_agg(k::text, ',' order by id)), md5(string_agg(j::text, ',' order by id)) from c2;
select id, n, length(t), length(v), length(b), k ->> 'g', j ->> 'a' from c2 order by id limit 12;
select sum(pg_column_size(t)) < 40000 as t, sum(pg_column_size(v)) < 30000 as v from c2;

-- some rows, other columns, and what is computed of them
create table c3 (k jsonb, x text, id bigint, y text, l int);
insert into c3 select k, t, id, t, length(t) from src where n > 2;
select id, length(x), x = y, l, k ->> 'g' from c3 order by id;
insert into c3 (y, id, x) select v, id + 100, upper(t) from src where t like 'word%' and id < 20;
select id, length(x), left(x, 10), length(y), left(y, 4), l from c3 where id > 100 order by id;
insert into c3 (id, x) select id + 200, coalesce(t, 'none') from src where id < 8;
select id, length(x), left(x, 12) from c3 where id > 200 order by id;
insert into c3 (id, x, y) select n + 300, a.t, b.t from src a join lateral (select t from src b where b.id = a.id + 1) b on true where a.id in (3, 9);
select id, length(x), length(y) from c3 where id > 300 order by id;
insert into c3 (id, x) select id + 400, t from src order by id desc limit 3;
insert into c3 (id, x) select id + 500, t from src where id = 3 union all select id + 500, v from src where id = 5;
insert into c3 (id, x) with s as (select * from src where id = 4) select id + 600, t from s;
insert into c3 (id, x) select max(id) + 700, max(t) from src group by n;
insert into c3 (id, x) select distinct 800, t from src where id = 3;
select id, length(x), md5(x) from c3 where id > 400 order by id, x;
create table c4 (big, twice, other) as select t, t, id * 2 from src where id between 3 and 6;
select length(big), big = twice, other from c4 order by other;
create table c5 as select id, t from src with no data;
create table if not exists c5 as select id, t from src;
select count(*) from c5;

-- limits of a length
create table l1 (id int, v varchar(5000));
insert into l1 select id, v from src;
insert into l1 select id, t from src where id = 3;
create table l2 (id int, v varchar(1000));
insert into l2 select id, v from src where id < 3;
insert into l2 select id, t from src where id in (1, 3);
insert into l2 select id, t from src where id in (1, 7);
create table l3 (id int, v varchar(9000), x text);
insert into l3 select id, v, v from src;
create table l4 (id int, c char(4000));
insert into l4 select id, v from src where id = 5;
select (select md5(string_agg(v, ',' order by id)) from l1 where v like 'v%') = (select mv from src_sum), (select count(*) from l2), (select md5(string_agg(v, ',' order by id)) from l3) = (select mv from src_sum), (select count(*) from l3 where x is distinct from v), (select length(c) from l4);

-- what is checked, and its messages
create table q1 (id int primary key, t text not null, n int check (n < 4));
insert into q1 select id, t, 0 from src;
insert into q1 select id, t, n from src where id % 6 = 3;
insert into q1 select id % 3, t, 0 from src where id % 6 = 3;
insert into q1 select id, t, 0 from src where id % 6 in (1, 2, 3);
select id, length(t), n from q1 order by id limit 5;
insert into q1 select id, t, 0 from src where id = 3;
insert into q1 select id, t, 0 from src where id = 3 on conflict (id) do update set t = q1.t || excluded.t returning id, length(t);
create table q2 (id int, t text check (length(t) < 5000));
insert into q2 select id, t from src where id < 10;
insert into q2 select id, t || t from src where id = 3;
insert into q2 select 1, repeat(t, 2) from src where id = 9;
select count(*), sum(length(t)) from q2;
create table q3 (id serial, t text, len int generated always as (length(t)) stored);
insert into q3 (t) select t from src where id < 6;
select id, length(t), len from q3 order by id;
create domain small_text as text check (length(value) < 4000);
create table q4 (id int, t small_text);
insert into q4 select id, t from src where id = 2;
insert into q4 select id, t from src where id = 3;
insert into q1 (id, t) select id + 1000, t from src where id = 3 returning id, length(t), left(t, 8);

-- indexes, triggers and foreign keys that read a new row
create table i1 (id int primary key, t text, k jsonb);
create index on i1 (md5(t));
create index on i1 using gin (k);
create index on i1 (id) where t like 'word 9%';
insert into i1 select id, t, k from src;
set enable_seqscan = off;
select id from i1 where md5(t) = (select md5(t) from src where id = 11);
select id from i1 where k @> '{"g": 17}';
select id from i1 where t like 'word 9%' and id > 0;
reset enable_seqscan;
create table g1 (id int references i1, t text);
insert into g1 select id, t from src where id < 20;
insert into g1 select id + 30, t from src where id between 8 and 12;
select count(*), sum(length(t)) from g1;
create function shorten() returns trigger language plpgsql as $$ begin new.t := left(new.t, 9); return new; end $$;
create function tell() returns trigger language plpgsql as $$ begin raise notice '% %', tg_op, coalesce(length(new.t), -1); return null; end $$;
create function told() returns trigger language plpgsql as $$ begin raise notice '% %', tg_op, length(old.t); return null; end $$;
create function totals() returns trigger language plpgsql as $$ declare n bigint; begin select sum(length(t)) into n from changed; raise notice '% %', tg_op, n; return null; end $$;
create table r1 (id int, t text);
create trigger a before insert on r1 for each row execute function shorten();
insert into r1 select id, t from src where id in (3, 4);
drop trigger a on r1;
create trigger b after insert on r1 for each row execute function tell();
insert into r1 select id, t from src where id in (3, 4, 6);
drop trigger b on r1;
create trigger c after insert on r1 referencing new table as changed for each statement execute function totals();
insert into r1 select id, t from src where id in (3, 4, 5);
select id, length(t) from r1 order by 1, 2;

-- the same table, and the transaction's own rows
create table s1 (id int, t text);
insert into s1 select id, t from src where id < 5;
insert into s1 select id + 10, t from s1;
insert into s1 select id + 20, t from s1 where t is not null;
select id, length(t), md5(t) from s1 order by id;
begin;
insert into s1 values (100, repeat('own ', 900));
update s1 set t = repeat('new ', 800) where id = 3;
delete from s1 where id = 4;
insert into s1 select id + 200, t from s1 where id in (3, 4, 100);
savepoint a;
insert into s1 select id + 300, t from s1 where id = 100;
rollback to a;
create table s2 as select * from s1 where id > 50;
insert into s2 select id + 1, t from s2;
select id, length(t), left(t, 8) from s2 order by id;
commit;
select id, length(t), left(t, 8) from s1 where id > 50 or id < 5 order by id;

-- columns that come later
alter table s2 add column d text default repeat('default ', 700), add column e int default 5;
insert into s2 values (900, 'x', repeat('given ', 700), 6), (901, 'y', null, 7);
create table s3 as select * from s2;
select id, length(t), length(d), left(d, 8), e from s3 order by id;
create table s4 (d text, id int);
insert into s4 select d, id from s2;
select id, length(d), left(d, 8) from s4 order by id;
alter table s4 drop column d;
alter table s4 add column f text;
insert into s4 select id + 1000, t from s2;
select id, length(f) from s4 order by id;

-- storage
create table e1 (id int, t text, b bytea);
alter table e1 alter column t set storage external;
insert into e1 select id, t, b from src where id in (3, 4, 5);
insert into e1 values (9, repeat('plain ', 1000), null);
select id, case when id = 9 then pg_column_size(t) end, pg_column_size(t) < 1000 as t, pg_column_size(b) < 1000 as b from e1 order by id;
create table e2 (id int, t text);
insert into e2 select id, t from e1;
select id, pg_column_size(t) < 1000 from e2 order by id;
create table e3 as select * from e1;
select id, pg_column_size(t) < 1000, length(t) from e3 order by id;

-- partitions, inheritance, temporary tables and views
create table p1 (id int, t text) partition by range (id);
create table p11 partition of p1 for values from (1) to (20);
create table p12 partition of p1 for values from (20) to (100);
insert into p1 select id, t from src;
select tableoid::regclass, count(*), sum(length(t)) from p1 group by 1 order by 1;
create table p2 as select * from p1;
insert into p12 select id + 40, t from p11;
insert into p11 select id + 40, t from p11 where id < 5;
select (select sum(length(t)) from p2), (select sum(length(t)) from p1);
create table h1 (extra int) inherits (s1);
insert into h1 select id + 5000, t, 1 from src where id < 5;
create table h2 as select * from s1 where id > 4000;
create table h3 as select * from only s1 where id > 4000;
select (select count(*) from h2), (select count(*) from h3), (select sum(length(t)) from h2);
create temp table m1 as select id, t from src where id < 10;
insert into m1 select id + 10, t from src where id < 10;
create table m2 as select * from m1;
select count(*), sum(length(t)) from m2;
create view w1 as select id, t from src where n = 3;
create table w2 as select * from w1;
select count(*), sum(length(t)) from w2;
create materialized view w3 as select id, t, v from src where n < 3;
create unique index on w3 (id);
select count(*), sum(length(t)), md5(string_agg(v, ',' order by id)) from w3;
insert into src (id, n, t) values (41, 1, repeat('later ', 900));
refresh materialized view w3;
select count(*), sum(length(t)), md5(string_agg(v, ',' order by id)) from w3;
delete from src where id = 41;
refresh materialized view concurrently w3;
select count(*), sum(length(t)) from w3;

-- rows that go
begin;
delete from c1;
select count(*) from c1;
rollback;
select count(*), sum(length(t)) from c1;
delete from c1 where n = 2;
delete from c1 where t like 'word 9 %';
delete from c1 using src where src.id = c1.id and src.t = c1.t and src.id < 12;
delete from c1 where id in (select id from src where length(t) > 4000) returning id, length(t), length(v), left(k ->> 'list', 5);
select id, length(t), length(v) from c1 order by id;
delete from i1 where id = 25;
delete from i1 where id < 3;
delete from g1 where id < 12;
delete from i1 where id < 3;
select count(*) from i1;
set enable_seqscan = off;
select id from i1 where md5(t) = (select md5(t) from src where id = 2);
select id from i1 where k @> '{"g": 2}';
reset enable_seqscan;
insert into i1 select id, t, k from src where id < 3;
create table g2 (id int primary key, t text);
create table g3 (id int references g2 on delete cascade, t text);
insert into g2 select id, t from src;
insert into g3 select id, t from src;
delete from g2 where t like 'word%';
select (select count(*) from g2), (select count(*) from g3), (select sum(length(t)) from g3);
drop trigger c on r1;
create trigger d after delete on r1 for each row execute function told();
delete from r1 where id = 4;
drop trigger d on r1;
create trigger e after delete on r1 referencing old table as changed for each statement execute function totals();
delete from r1;
delete from p1 where id between 15 and 25;
delete from s1 where id > 4000;
select (select count(*) from p1), (select count(*) from h1);
drop view src_sum, w1;
drop materialized view w3;
drop table src, c1, c2, c3, c4, c5, l1, l2, l3, l4, q1, q2, q3, q4, g1, i1, r1, h1, s1, s2, s3, s4, e1, e2, e3, p1, p2, h2, h3, m1, m2, w2, g3, g2;
drop domain small_text;
drop function shorten, tell, told, totals;
