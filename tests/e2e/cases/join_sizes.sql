-- chains of inner joins over tables of very different sizes, in every order
create schema join_sizes;
set search_path = join_sizes;
create table big (id int primary key, a int, b int, v numeric, pad text);
insert into big select i, i % 500, case when i % 19 = 0 then null else i % 20000 end, (i % 997)::numeric / 100, repeat('p', 60) from generate_series(1, 60000) i;
create table mid (id int primary key, big int, dim int, t text, pad text);
insert into mid select i, case when i % 23 = 0 then null else (i * 13) % 60000 + 1 end, i % 300, 't' || i % 40, repeat('q', 60) from generate_series(1, 50000) i;
create table dim (id int primary key, k int, name text);
insert into dim select i, i % 25, 'd' || i from generate_series(1, 300) i;
create table twice (k int, n int);
insert into twice select i % 25, i from generate_series(1, 50) i;
insert into twice values (null, 99), (null, 98);
create table none (id int);
analyze;
select count(*), sum(big.a), sum(big.v) from big join mid on mid.big = big.id join dim on dim.id = mid.dim where dim.k = 3;
select count(*), sum(big.a), sum(big.v) from dim join mid on dim.id = mid.dim join big on mid.big = big.id where dim.k = 3;
select count(*), sum(big.a), sum(big.v) from big, mid, dim where mid.big = big.id and dim.id = mid.dim and dim.k = 3;
select count(*), sum(big.a), min(mid.t), max(dim.name) from dim join mid on dim.id = mid.dim join big on mid.big = big.id;
select dim.k, count(*), sum(big.a), avg(big.v) from big join mid on mid.big = big.id join dim on dim.id = mid.dim group by dim.k order by dim.k;
select dim.k, count(*), sum(twice.n) from big join mid on mid.big = big.id join dim on dim.id = mid.dim join twice on twice.k = dim.k group by dim.k order by 2 desc, 1 limit 5;
select count(*), sum(twice.n) from twice join dim on dim.k = twice.k join mid on mid.dim = dim.id join big on big.id = mid.big and big.a < 50;
-- conditions in ON that read one table, both, or none
select count(*), sum(big.a) from big join mid on mid.big = big.id and mid.t = 't7' join dim on dim.id = mid.dim and dim.k in (1, 2, 3);
select count(*), sum(big.a) from dim join mid on dim.id = mid.dim and dim.k < 5 and mid.id > 20000 join big on mid.big = big.id and big.a <> mid.dim;
select count(*), sum(big.a) from big join mid on mid.big = big.id and mid.dim < big.a join dim on dim.id = mid.dim where big.b > 10000 or dim.k = 1;
select count(*), sum(big.a) from dim join mid on true join big on big.id = mid.big where dim.id = 5 and mid.dim = 7;
select count(*) from big join none on none.id = big.id join mid on mid.big = big.id;
-- an equality through a third table
select count(*), sum(big.a) from big join mid on mid.big = big.id join mid m2 on m2.big = big.id where m2.t = 't5' and m2.dim = 5;
select count(*), sum(x.a) from big x join big y on y.id = x.b join dim on dim.id = y.a where dim.name = 'd17';
-- joins whose order can't change
select count(*), sum(big.a), count(dim.id) from big join mid on mid.big = big.id left join dim on dim.id = mid.dim and dim.k = 3;
select count(*), count(big.id), count(dim.id) from dim left join mid on dim.id = mid.dim join big on mid.big = big.id;
select count(*), sum(big.a) from big join (select big as id, dim from mid where t = 't1') m using (id) join dim on dim.id = m.dim;
select count(*), sum(q.n) from (select count(*) as n from big join mid on mid.big = big.id join dim on dim.id = mid.dim group by dim.name) q;
-- rows, sorted
select big.id, mid.id, dim.name from dim join mid on dim.id = mid.dim join big on mid.big = big.id where dim.k = 3 order by mid.id limit 5;
select big.id, mid.id, dim.name, twice.n from twice join dim on dim.k = twice.k join mid on mid.dim = dim.id join big on big.id = mid.big order by mid.id desc, twice.n limit 6;
select * from (select dim.id as d, big.id as b, mid.t from dim join mid on dim.id = mid.dim join big on mid.big = big.id order by mid.id, 1 offset 1000 limit 3) q order by b;
select big.id, m.id from mid m join big on big.id = m.big where big.a = 499 and m.dim = 17 order by 1, 2;
-- whole numbers of different sizes
create table sizes (i2 int2, i4 int4, i8 int8);
insert into sizes select case when i % 5 = 0 then null else i end, i * 3, i * 7 from generate_series(-50, 3000) i;
insert into sizes values (32767, 2147483647, 9223372036854775807), (-32768, -2147483648, -9223372036854775808);
select count(*), sum(big.a), sum(sizes.i4) from big join sizes on sizes.i8 = big.id;
select count(*), sum(big.a), sum(sizes.i4) from sizes join big on sizes.i2 = big.b;
select count(*), sum(x.i4) from sizes x join sizes y on x.i2 = y.i8 and x.i8 > y.i4;
select count(*), sum(x.i4) from sizes x left join sizes y on x.i8 = y.i2;
select x.i2, y.i8 from sizes x full join sizes y on x.i2 = y.i8 where x.i4 > 8970 or y.i8 > 20980 order by 1, 2;
select count(*) from big where id in (select i8 from sizes) and a not in (select i2 from sizes where i2 is not null);
select count(*) from sizes where i8 = any (select id from big) or exists (select 1 from mid where mid.big = sizes.i8 and mid.dim = 7);
select count(*), sum(big.a) from sizes join mid on mid.big = sizes.i8 join big on big.id = sizes.i8 join dim on dim.id = mid.dim where dim.k = 4;
-- errors
select count(*) from dim join mid on dim.id = mid.dim join big on mid.big = big.id where 1 / (dim.k - 100) = 0;
select count(*) from dim join mid on dim.id = mid.dim join big on mid.big = big.id where 1 / (big.a - 7) = 0;
drop schema join_sizes cascade;
