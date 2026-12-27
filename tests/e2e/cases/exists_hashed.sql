-- EXISTS, NOT EXISTS and IN over tables that are large enough to be read by several threads, and over small ones
create schema exists_hashed;
set search_path = exists_hashed;
create table o (id int primary key, a int, t text, n numeric, d date, pad text);
insert into o select i, case when i % 11 = 0 then null else i % 5000 end, case when i % 13 = 0 then null else 'k' || i % 3000 end, case when i % 17 = 0 then null else (i % 700)::numeric / 10 end, date '2024-01-01' + i % 400, repeat('x', 60) from generate_series(1, 70000) i;
create table s (id int primary key, a int, b bigint, t text, n numeric, d date, x int);
insert into s select i, case when i % 7 = 0 then null else i * 3 end, i * 5, case when i % 9 = 0 then null else 'k' || i * 2 end, case when i % 8 = 0 then null else (i % 300)::numeric(10, 3) / 5 end, date '2024-06-01' + i % 90, i % 50 from generate_series(1, 3000) i;
create table few (id int, a int, t text);
insert into few values (1, 3, 'k2'), (2, null, 'k4'), (3, 9, null), (4, 100000, 'none');
create table none (a int, t text);
analyze;
select count(*), sum(id) from o where exists (select 1 from s where s.a = o.a);
select count(*), sum(id) from o where not exists (select 1 from s where s.a = o.a);
select count(*), sum(id) from o where exists (select * from s where s.a = o.a and s.x < 10);
select count(*), sum(id) from o where not exists (select from s where o.a = s.a and s.x < 10 and s.t is not null);
select count(*), sum(id) from o where exists (select 1 from s where s.t = o.t);
select count(*), sum(id) from o where not exists (select 1 from s where s.t = o.t);
select count(*), sum(id) from o where exists (select 1 from s where s.n = o.n);
select count(*), sum(id) from o where exists (select 1 from s where s.d = o.d);
select count(*), sum(id) from o where exists (select 1 from s where s.b = o.a);
select count(*), sum(id) from o where exists (select 1 from s where s.b = o.a + 1);
select count(*), sum(id) from o where exists (select 1 from s where s.a = o.a and s.t = o.t);
select count(*), sum(id) from o where not exists (select 1 from s where s.a = o.a and s.n = o.n);
-- conditions on the outer row alone, and ones that ask for more than equal values
select count(*), sum(id) from o where exists (select 1 from s where s.a = o.a and o.id > 60000);
select count(*), sum(id) from o where not exists (select 1 from s where s.a = o.a and o.id > 60000);
select count(*), sum(id) from o where id < 3000 and exists (select 1 from s where s.a = o.a and s.x < o.id % 40);
select count(*), sum(id) from o where id < 3000 and exists (select 1 from s where s.a = o.a and s.n is distinct from o.n);
-- what is around it
select count(*), sum(id) from o where exists (select 1 from s where s.a = o.a) and not exists (select 1 from s where s.t = o.t) and n > 5;
select count(*), sum(id) from o where exists (select 1 from s where s.a = o.a) or exists (select 1 from few where few.t = o.t);
select exists (select 1 from s where s.a = o.a) as e, count(*), sum(id) from o group by 1 order by 1;
select a % 3 as g, count(*) from o where exists (select 1 from s where s.a = o.a and s.x = 7) group by 1 order by 1;
select id, a, t from o where exists (select 1 from s where s.a = o.a and s.x = 7) order by id limit 5;
select id, a from o where exists (select 1 from s where s.a = o.a) and not exists (select 1 from s where s.t = o.t) order by a desc, id limit 5;
select o.id, few.id from o join few on few.a = o.a where exists (select 1 from s where s.a = o.a) order by 1, 2 limit 4;
-- LIMIT, OFFSET, aggregates and lists of its own
select count(*) from o where exists (select 1 from s where s.a = o.a limit 1);
select count(*) from o where exists (select 1 from s where s.a = o.a limit 0);
select count(*) from o where id < 2000 and exists (select 1 from s where s.x = o.a offset 1);
select count(*) from o where id < 2000 and exists (select count(*) from s where s.a = o.a);
select count(*) from o where id < 2000 and exists (select s.x from s where s.a = o.a group by s.x having count(*) > 1);
select count(*) from o where id < 2000 and exists (select 1 / 0 from s where s.a = o.a);
select count(*) from o where exists (select 1 from none where none.a = o.a);
select count(*) from o where not exists (select 1 from none where none.a = o.a);
select count(*) from o where exists (select 1 from s where s.a = 9);
-- errors come for the rows that they come for in PostgreSQL
select count(*) from o where exists (select 1 from s where s.a = o.a and 1 / (s.id - 5) = 0);
select count(*) from none where exists (select 1 from s where s.a = none.a and 1 / (s.id - 5) = 0);
-- IN and NOT IN
select count(*), sum(id) from o where a in (select a from s where x < 10);
select count(*), sum(id) from o where a not in (select a from s where x < 10);
select count(*), sum(id) from o where a not in (select a from s where a is not null and x < 10);
select count(*), sum(id) from o where a in (select b from s);
select count(*), sum(id) from o where t in (select t from s where x > 40);
select count(*), sum(id) from o where t not in (select t from s where x > 40 and t is not null) and a = 3;
select count(*), sum(id) from o where n in (select n from s);
select count(*), sum(id) from o where n <> all (select n from s where n is not null);
select count(*) from o where a in (select a from none);
select count(*) from o where a not in (select a from none);
select a in (select a from s where x < 10) as i, count(*) from o group by 1 order by 1;
select b, count(*) from (select a in (select max(a) from s group by x) as b from o) q group by b order by b;
-- small tables
select id from few where exists (select 1 from s where s.a = few.a) order by id;
select id from few where not exists (select 1 from s where s.a = few.a) order by id;
select id from few where not exists (select 1 from few f where f.a = few.a) order by id;
select id, exists (select 1 from o where o.a = few.a), t in (select t from s) from few order by id;
select a, count(*) from few group by grouping sets ((a), ()) having exists (select 1 from s where s.a = few.a) order by a;
-- writes
update few set t = 'seen' where exists (select 1 from s where s.a = few.a) returning id, t;
delete from few where not exists (select 1 from s where s.a = few.a) returning id;
prepare p (int) as select count(*) from o where exists (select 1 from s where s.a = o.a and s.x < $1);
execute p (5);
execute p (50);
execute p (null);
drop schema exists_hashed cascade;
