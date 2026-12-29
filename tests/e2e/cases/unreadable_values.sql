-- What can be written can be read again: no column of a type without a definition, and no value that the store refuses.
create function uv_void() returns void language sql as $$ $$;
create function uv_record() returns record language sql as $$ select 1, 'x'::text $$;
create table uv1 as select row(1, 2) as r;
create table uv1 (z) as select row(1, 2) as r;
create table uv1 as select array[row(1, 2)] as r;
create table uv1 as select array_agg(row(1, 2)) as q;
create table uv1 as select uv_record() as f;
create table uv1 as select x from (select 1 a, 2 b) x;
create table uv1 as values (row(1, 2));
create table uv1 as select row(1, 2) as r with no data;
create temp table uv1 as select row(1, 2) as r;
select row(1, 2) as r into uv1;
create view uv2 as select row(1, 2) as r;
create view uv2 (z) as select r from (select row(1, 2) as r) s;
create materialized view uv3 as select row(1, 2) as r;
create table uv1 as select uv_void() as v;
create view uv2 as select uv_void() as v;
create table uv1 as select most_common_vals from pg_stats;
select count(*) from pg_class where relname in ('uv1', 'uv2', 'uv3');
create type uv_pair as (a int, b text);
create table uv4 as select (1, 'x')::uv_pair as p, array[(2, 'y')::uv_pair] as ps;
create table uv5 as select u from uv4 u;
select p::text, ps::text from uv4;
select u::text from uv5;
-- A circle can have a negative radius, although input refuses one.
create table uv6 as select circle(point(0, 0), -5) as c, array[circle(point(1, 1), -1)] as cs;
select * from uv6;
update uv6 set c = circle(point(1, 2), -3) returning c;
analyze uv6;
-- The limits of a tsvector hold wherever one is made.
select length(array_to_tsvector(array[repeat('x', 2046)]));
select array_to_tsvector(array[repeat('x', 2047)]);
select length(repeat('x', 2046)::tsvector);
select repeat('x', 2047)::tsvector;
select numnode(repeat('x', 2046)::tsquery);
select length(to_tsvector('simple', repeat('x', 2046))), length(to_tsvector('simple', repeat('x', 2047)));
create table uv7 as select array_to_tsvector(array_agg('w' || g)) as v from generate_series(1, 140000) g;
select length(v), v @@ 'w139999' as found from uv7;
update uv7 set v = v || array_to_tsvector(array['y', 'z']);
select length(v), v @@ 'y & w1' as found from uv7;
select array_to_tsvector(array_agg('w' || g)) || array_to_tsvector(array_agg('y' || g)) from generate_series(1, 95000) g;
select length((select string_agg('w' || g || repeat('x', 20), ' ') from generate_series(1, 100000) g)::tsvector);
-- A tsquery can grow beyond what its text form may have.
do $$ declare q tsquery := 'a'; begin for i in 1..17 loop q := q && q; end loop; raise notice '% % %', numnode(q), q @@ 'a'::tsvector, q @@ 'x'::tsvector; end $$;
select numnode(plainto_tsquery('simple', repeat('x ', 40000) || 'x'));
-- ANALYZE of values that are too wide to keep.
create table uv9 as select ('[' || repeat('(1,2),', 30000) || '(3,4)]')::path as p, array_to_tsvector(array(select 'w' || g || ':' || i from generate_series(1, 90000 / (1 + (i % 2) * 1000)) g)) as v, array[repeat('a' || i % 2, 20000), repeat('b', 20000)] as t, i % 2 as n from generate_series(1, 6) i;
analyze uv9;
select attname, null_frac, n_distinct, most_common_vals from pg_stats where tablename = 'uv9' and attname in ('p', 'n') order by 1;
create table uv10 as select point(1, 1) as a, box(point(1, 1), point(2, 2)) as b, circle(point(1, 1), 1) as c, lseg(point(1, 1), point(2, 1)) as d, line '{1,2,3}' as e, polygon '((1,1),(2,2))' as f, path '((1,1),(2,2))' as g, json '1' as h, tsquery 'a' as k from generate_series(1, 4) i;
analyze uv10;
select attname, null_frac, avg_width, n_distinct, most_common_vals, histogram_bounds is null as h from pg_stats where tablename = 'uv10' order by 1;
drop table uv4, uv5, uv6, uv7, uv9, uv10;
drop function uv_void(), uv_record();
drop type uv_pair;
