-- What aggregates keep of the values that they read, and how rows find their groups.
-- setup
drop schema if exists group_values cascade;
create schema group_values;
set search_path = group_values;
create type mood as enum ('low', 'mid', 'high');
create table few (id int primary key, k int, t text, b bytea, f float8, n numeric, i interval, m mood, c char(6), a int[], j jsonb);
insert into few values
 (1, 1, 'b', '\x01', 1.5, 1.50, '1 day', 'high', 'ab', '{1,2}', '{"a": 1}'),
 (2, 1, null, null, 'NaN', 'NaN', null, null, null, null, null),
 (3, 1, 'abc', '\x0203', -1, 100000000000000000000.5, '2 hours', 'low', 'aa', '{3,4}', '[1]'),
 (4, 2, 'zz', '\xff', '-Infinity', -0.00001, '-1 month', 'mid', 'zz', '{0,9}', '"s"'),
 (5, 2, 'zzz', '\x', 3, 12345678.9012, '3 days', 'low', 'b', '{5,6}', '2'),
 (6, null, null, null, null, null, null, null, null, null, null),
 (7, 3, '', '\x00', 0, 0, '0', 'mid', '', '{}', 'null');
select k, min(t collate "C"), max(t collate "C"), min(f), max(f), min(n), max(n), min(i), max(i), min(m)::text, max(m)::text from few group by k order by k;
select min(c), max(c), min(a), max(a), max(t collate "C") filter (where k = 1), max(distinct t collate "C"), count(distinct t), count(distinct n) from few;
select k, sum(n), avg(n), sum(f), avg(f), sum(i), avg(i), sum(id), avg(id) from few where id not in (2) group by k order by k;
select string_agg(t, ',' order by id), string_agg(t, t order by id desc), string_agg(b, '\x2c'::bytea order by id) from few;
select string_agg(t, ','), string_agg(b, b), array_agg(t), json_agg(t), jsonb_agg(j), jsonb_object_agg(id, t), json_object_agg(id, a) from (select * from few order by id) x;
select array_agg(a order by id) from few where id in (1, 3, 4);
select bit_and(id), bit_or(id), bit_xor(id), bool_and(id > 1), bool_or(id > 6), any_value(t) filter (where id = 3) from few;
select max(upper(t) collate "C"), min(t || 'x' collate "C"), max(id + 1), sum(id + k), string_agg(t || '!', '-' order by id) from few;
select max('same'), min(null::text), count('x'), count(null), count(*) from few;
-- User aggregates get values of their own.
create function longer(text, text) returns text language sql immutable as 'select case when length($2) > length($1) then $2 else $1 end';
create aggregate longest(text) (sfunc = longer, stype = text, initcond = '');
select k, longest(t), max(t collate "C") from few group by k order by k;
-- Keys of all kinds, computed ones and columns, in several sets.
select n, count(*) from few group by n order by n;
select f, i, count(*) from few group by f, i order by f, i;
select k, k % 2 as odd, m::text as mood, count(*), max(t collate "C"), grouping(k, k % 2, m) from few group by grouping sets ((k), (k % 2), (m, k), ()) order by 6, 1, 2, 3;
select k + 1 as next, t, count(*) from few group by rollup (k + 1, t) order by 1, t collate "C", 3;
select 'a' || k as x, b, sum(id) from few group by cube ('a' || k, b) order by 1, b, 3;
select x, count(*) from (values (0::float8), ('-0'), ('NaN'), ('NaN'), (null), (null)) v(x) group by x order by x;
select x, y, count(*) from (values ('a', 'bc'), ('ab', 'c'), ('', 'abc'), ('abc', ''), ('a', 'bc')) v(x, y) group by x, y order by x collate "C", y collate "C";
select k, unnest(a) as u, count(*), max(t collate "C") from few group by k, u order by k, u;
-- More groups than fit at first, for one thread and for several.
create table many (id int primary key, t text, r text, n numeric(12,2), b bigint, d date);
insert into many select g, 'row ' || lpad(g::text, 6, '0'), 'row ' || lpad((40001 - g)::text, 6, '0'), g / 4.0, g::bigint * 4294967296, date '2026-01-01' + g % 9 from generate_series(1, 40000) g;
analyze many;
select max(t), min(t), max(r), min(r), max(n), min(n), sum(n), avg(n), max(b), sum(b), max(d) from many;
select count(*), sum(c), min(m), max(m) from (select t, count(*) c, max(r) m from many group by t) x;
select count(*), sum(c) from (select b, count(*) c from many group by b) x;
select d, count(*), sum(n), avg(n), max(t), max(r) filter (where id % 2 = 0) from many group by d order by d;
select d, id % 2 as odd, count(*), max(t) from many group by grouping sets ((d), (id % 2), ()) order by d, odd;
set max_parallel_workers_per_gather = 0;
select max(t), min(t), max(r), min(r), max(n), min(n), sum(n), avg(n), max(b), sum(b), max(d) from many;
select count(*), sum(c), min(m), max(m) from (select t, count(*) c, max(r) m from many group by t) x;
select d, id % 2 as odd, count(*), max(t) from many group by grouping sets ((d), (id % 2), ()) order by d, odd;
-- Errors come from the first row that has one.
select sum(b * 1000000) from many;
select sum(9223372036854775807 - id) filter (where id < 3) from many;
select d, sum(id::int8 * 4611686018427387904) from many group by d;
select id % 3, max(10 / (id - 20000)) from many group by 1;
select sum(x) from (values (1.7e308::float8), (1.7e308)) v(x);
select sum(x) from (values (interval '1 day'), (interval '2 days')) v(x);
reset max_parallel_workers_per_gather;
-- Windows: with peers and without, and frames that need the rows again.
select id, rank() over w, dense_rank() over w, percent_rank() over w, cume_dist() over w, count(*) over w, max(id) over w
 from few window w as (partition by k % 2 order by m) order by id;
select id, k, row_number() over (partition by k order by id), lag(id) over (order by id), ntile(3) over (order by id), lead(t, 2, 'none') over (order by id) from few order by id;
select id, max(t collate "C") over (order by id), min(t collate "C") over (partition by k order by id), sum(n) over (partition by k order by id), string_agg(t, ',') over (order by id) from few where id <> 2 order by id;
select id, max(id) over (order by id rows between 1 preceding and 1 following), sum(id) over (order by id rows between 1 preceding and 1 following exclude current row), first_value(t) over (order by id rows 1 preceding), last_value(k) over (order by k), nth_value(id, 2) over (order by id) from few order by id;
select sum(r), max(r), sum(p) from (select row_number() over (partition by d order by n) r, rank() over (partition by d order by id % 50) p from many) x;
select k, sum(sum(id)) over (order by k), max(max(t collate "C")) over (order by k) from few group by k order by k;
reset search_path;
drop schema group_values cascade;
