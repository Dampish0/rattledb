-- Joins whose equal sides are computed from the columns.
create table ej_a(id int, small smallint, big bigint, name text, n numeric, f float8, d date);
create table ej_b(id int, small smallint, big bigint, name text, n numeric, f float8, d date);
insert into ej_a select g, g % 50, g * 3, 'Name' || g, g / 4.0, g / 8.0, date '2026-01-01' + g from generate_series(1, 2000) g;
insert into ej_b select g, g % 50, g * 2, 'nAME' || g, g / 2.0, g / 4.0, date '2026-01-03' + g from generate_series(1, 2000) g;
insert into ej_a values (null, null, null, null, null, null, null), (0, 0, 0, '', 0, '-0', null);
insert into ej_b values (null, null, null, null, null, null, null), (0, 0, 0, '', 0.000, 0, null), (-1, 1, 1, 'x', 'NaN', 'NaN', 'infinity');
select count(*), sum(a.id), sum(b.id) from ej_a a join ej_b b on b.id = a.id + 1;
select count(*), sum(a.id), sum(b.id) from ej_a a join ej_b b on a.id - 1 = b.id * 2;
select count(*), sum(a.id), sum(b.id) from ej_a a, ej_b b where a.big + 1 = b.big - 1 and a.id <> b.id;
select count(*), sum(a.id) from ej_a a join ej_b b on lower(a.name) = lower(b.name);
select count(*), sum(a.id), sum(b.id) from ej_a a join ej_b b on a.n * 2 = b.n;
select count(*), sum(a.id), sum(b.id) from ej_a a join ej_b b on a.f * 2 = b.f;
select count(*), sum(a.id), sum(b.id) from ej_a a join ej_b b on a.d = b.d - 2;
select count(*), sum(a.id), sum(b.id) from ej_a a join ej_b b on a.id::text = b.big::text;
select count(*), sum(a.id), sum(b.id) from ej_a a join ej_b b on coalesce(a.id, 7) = coalesce(b.id, 8) + 1;
select count(*), sum(a.id), sum(b.id) from ej_a a join ej_b b on case when a.id > 1000 then a.id else -a.id end = b.id and a.small = b.small;
select count(*), sum(a.id), sum(b.id) from ej_a a join ej_b b on a.id + b.id = 9 where a.id < 20;
-- Outer joins keep the rows without a partner once.
select count(*), count(a.id), count(b.id) from ej_a a left join ej_b b on b.id = a.id + 500;
select count(*), count(a.id), count(b.id) from ej_a a right join ej_b b on b.id = a.id + 500;
select count(*), count(a.id), count(b.id) from ej_a a full join ej_b b on b.id = a.id + 500;
select a.id, b.id from ej_a a left join ej_b b on b.id = a.id * 1000 where a.id < 4 order by 1, 2;
-- Three tables, and a sub-query.
select count(*), sum(c.id) from ej_a a join ej_b b on b.id = a.id + 1 join ej_a c on c.id = b.id * 2 - 1;
select count(*) from ej_a a join (select id * 2 as twice from ej_b) b on b.twice = a.id + 1;
-- Tables separated by commas.
select count(*), sum(a.id), sum(b.id) from ej_a a, ej_b b where b.id = a.id + 1;
select count(*), sum(a.id), sum(b.id) from ej_a a, ej_b b where lower(a.name) = lower(b.name) and a.id % 7 = 3;
select count(*), sum(c.id) from ej_a a, ej_b b, ej_a c where c.id = a.id + 5 and b.id = c.id * 2;
select count(*), sum(b.id) from ej_a a, ej_b b, ej_a c where lower(a.name) = lower(c.name) and b.id = c.id - 1;
select count(*) from ej_a a, ej_b b where b.id = a.id + 1 and 10 / a.id = 5;
select count(*) from ej_a a, ej_b b where b.id = 10 / a.id and a.id > 0 and b.id > 2;
select count(*) from ej_a a where exists (select 1 from ej_b b, ej_a c where b.id = c.id + 1 and c.id = a.id and a.id < 5);
-- A value that can't be computed is an error, unless its row was dropped before.
insert into ej_a(id) values (2147483647);
select count(*) from ej_a a join ej_b b on b.id = a.id + 1;
select count(*) from ej_a a join ej_b b on b.id = a.id + 1 where a.id < 2147483647;
select count(*) from ej_a a, ej_b b where b.id = a.id + 1;
select count(*) from ej_a a, ej_b b where b.id = a.id + 1 and a.id < 2147483647;
select count(*) from (select * from ej_a where id < 1000) a join ej_b b on b.id = a.id + 1;
insert into ej_b(id) values (-2147483648);
select count(*) from ej_a a join ej_b b on b.id - 1 = a.id;
-- Changes that read another table.
delete from ej_a where id = 2147483647;
delete from ej_b where id = -2147483648;
update ej_a set small = b.small + 100 from ej_b b where b.id = ej_a.id + 1990;
select count(*), sum(small) from ej_a where small >= 100;
delete from ej_a using ej_b b where b.id * 2 = ej_a.id;
select count(*), sum(id) from ej_a;
merge into ej_a t using ej_b s on t.id = s.id + 1 when matched then update set small = -1 when not matched then do nothing;
select count(*) from ej_a where small = -1;
drop table ej_a, ej_b;
