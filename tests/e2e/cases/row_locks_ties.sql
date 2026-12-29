-- Row locks with TABLESAMPLE and WITH TIES, LATERAL inside a parenthesised join, and notices before an error.
-- setup
DROP TABLE IF EXISTS lt_r;
-- setup
DROP FUNCTION IF EXISTS lt_nn(int);
create table lt_r(id int primary key, k int);
insert into lt_r select g, g/3 from generate_series(1,12) g;
select id from lt_r tablesample system (100) order by id limit 2 for update;
select id from lt_r tablesample bernoulli (0) for share;
select id from lt_r order by k fetch first 2 rows with ties for update;
select id, k from lt_r order by k fetch first 4 rows with ties for update skip locked;
select id, k from lt_r order by k fetch first 4 rows with ties for share nowait;
select id from lt_r order by k offset 1 fetch first 4 rows with ties for no key update;
select x.id, l.z from (lt_r x cross join lateral (select x.id * 2 z) l) where x.id < 3 order by 1;
select x.id, l.z from (lt_r x left join lateral (select y.k z from lt_r y where y.id = x.k) l on true) order by 1;
select a.id, x.id, l.z from lt_r a, (lt_r x cross join lateral (select x.id + a.id z) l) where a.id < 3 and x.id < 3 order by 1,2;
select a.id, l.z from lt_r a join (lt_r x cross join lateral (select x.id + 1 z) l) on a.id = x.id where a.id < 3 order by 1;
select a.id, j.z from lt_r a join (lt_r x cross join lateral (select x.id + 1 z) l) j on a.id = j.id where a.id < 3 order by 1;
select x.id, g from (lt_r x cross join generate_series(1, x.id) g) where x.id < 4 order by 1, 2;
select a.id, x.id, l.z from lt_r a left join (lt_r x join lateral (select a.id + 1 z) l on true) on true where a.id < 3 and x.id < 3 order by 1,2;
select a.id, x.id, l.z from lt_r a right join (lt_r x join lateral (select a.id + 1 z) l on true) on true;
do $$ begin raise notice 'one'; raise exception 'two'; end $$;
create function lt_nn(int) returns int language plpgsql as $$ begin raise notice 'n %', $1; if $1 > 2 then raise exception 'bad'; end if; return $1; end $$;
select lt_nn(id) from lt_r order by id;
do $$ begin raise notice 'one'; raise warning 'w'; perform 1/0; end $$;
create table if not exists lt_r(id int);
drop table if exists lt_none;
-- multi
drop table if exists lt_none; select 1/0;
-- end
drop table lt_r;
drop function lt_nn(int);
