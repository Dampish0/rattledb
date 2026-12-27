-- x = ANY (array) and x <> ALL (array) where a sub-query makes the array.
create table aq_t(id int primary key, small smallint, big bigint, name text, n numeric, d date);
insert into aq_t select g, g % 100, g * 10000000000, 'n' || g, g / 4.0, date '2026-01-01' + g from generate_series(1, 3000) g;
create table aq_s(v int, b bigint, t text, n numeric, d date);
insert into aq_s select g * 3, g * 30000000000, 'n' || g * 3, g * 0.5, date '2026-01-01' + g * 5 from generate_series(1, 1500) g;
select count(*) from aq_t where id = any(array(select v from aq_s));
select count(*) from aq_t where id <> all(array(select v from aq_s));
select count(*) from aq_t where not id = any(array(select v from aq_s));
select count(*) from aq_t where big = any(array(select b from aq_s));
select count(*) from aq_t where id = any(array(select v::bigint from aq_s));
select count(*) from aq_t where big = any(array(select v from aq_s));
select count(*) from aq_t where small = any(array(select v from aq_s));
select count(*) from aq_t where name = any(array(select t from aq_s));
select count(*) from aq_t where n = any(array(select n from aq_s));
select count(*) from aq_t where d = any(array(select d from aq_s));
select count(*) from aq_t where id = any((select array_agg(v) from aq_s));
select count(*) from aq_t where id = any((select array_agg(v) from aq_s)::bigint[]);
select count(*) from aq_t where id = any((select array_agg(v::text) from aq_s)::int[]);
-- Empty arrays, NULL arrays and NULL items.
select count(*) from aq_t where id = any(array(select v from aq_s where v < 0));
select count(*) from aq_t where id <> all(array(select v from aq_s where v < 0));
select count(*) from aq_t where id = any((select array_agg(v) from aq_s where v < 0));
select count(*) from aq_t where (id = any((select array_agg(v) from aq_s where v < 0))) is null;
select id, id = any(array(select case when v > 6 then null else v end from aq_s)) as found, id <> all(array(select case when v > 6 then null else v end from aq_s)) as missing from aq_t where id < 8 order by id;
select null::int = any(array(select v from aq_s)) as a, null::int = any(array(select v from aq_s where v < 0)) as b, null::int <> all(array(select v from aq_s where v < 0)) as c;
-- One that reads the row around it is made for each row.
select id, id = any(array(select v from aq_s where v < aq_t.small)) as own from aq_t where id between 4 and 9 order by id;
select count(*) from aq_t where id = any((select array_agg(v) from aq_s where v % 100 = aq_t.small));
-- An error in the sub-query.
select count(*) from aq_t where id = any(array(select 1 / (v - 9) from aq_s));
-- In a CTE, a join, an aggregate's filter, a prepared statement, and writes.
with w as (select v from aq_s where v > 2900) select count(*) from aq_t where id = any(array(select v from w));
select count(*), sum(x.id) from aq_t x join aq_t y on y.id = x.id + 1 where x.id = any(array(select v from aq_s)) and y.id <> all(array(select v + 4 from aq_s));
select count(*) filter (where id = any(array(select v from aq_s where v > 1000))) from aq_t;
prepare aq_p(int) as select count(*) from aq_t where id = any(array(select v from aq_s where v > $1));
execute aq_p(2000);
execute aq_p(2500);
update aq_t set name = 'changed' where id = any(array(select v from aq_s where v > 2990)) returning id;
delete from aq_t where id = any(array(select v from aq_s));
select count(*), min(id), max(id) from aq_t;
deallocate aq_p;
drop table aq_t, aq_s;
