-- Totals and groups that several threads add up from packed columns.
create schema columns_sweep;
set search_path = columns_sweep;
create table f (id int, day date, cust int, k int, price numeric(10,2), qty int, deep numeric(12,4), far bigint, none int);
create table d (id int, region text collate "C", rate numeric(6,3));
insert into f select g, date '2024-01-01' + g % 700, g::bigint * 7919 % 5003, case when g % 11 = 0 then null else g % 37 end, (g::bigint * 104729 % 100000)::numeric / 100, g % 50, case when g % 5 = 0 then null else (g::bigint * 15485863 % 90000000 - 45000000)::numeric / 10000 end, case when g % 3 = 0 then 9000000000000000000 else g end, null from generate_series(1, 120000) g;
insert into d select g, case when g % 6 = 5 then null else 'r' || g % 6 end, (g % 1000)::numeric / 1000 from generate_series(0, 4000) g;
analyze f;
analyze d;
-- The first ones pack the columns.
select count(*), sum(price), sum(deep), sum(qty), max(day), max(cust), max(k), max(far), max(none) from f where id > 5;
select count(*), sum(price), sum(deep), sum(qty), max(day), max(cust), max(k), max(far), max(none) from f where id > 5;
select count(*), sum(price), sum(deep), sum(qty), max(day), max(cust), max(k), max(far), max(none) from f where id > 5;
-- Conditions.
select count(*) from f where price > 500 and qty < 10;
select count(*), count(deep), count(k), count(none) from f where price > 990.005;
select count(*) from f where price > 999.99 or qty = 3;
select count(*) from f where price = 47.291;
select count(*) from f where price < -1;
select count(*), min(id), max(id) from f where price in (1.00, 47.29, 47.291, 999.99, null);
select count(*), sum(qty) from f where price not in (1.00, 2.00);
select count(*), sum(qty) from f where price not in (1.00, null);
select count(*), min(price), max(price), sum(deep) from f where cust in (7, 9, 5000, 6000);
select count(*), min(deep), max(deep) from f where deep is null or deep > 4499.9;
select count(*), min(day), max(day) from f where day between '2024-02-01' and '2024-02-10' and k is not null;
select sum(k), avg(k), min(k), max(k), count(*) from f where id = -4;
-- Groups.
select k, count(*), sum(price), avg(price), min(price), max(price) from f group by k order by k;
select k, count(k), count(deep), sum(deep), min(deep), max(deep), sum(none), max(none) from f group by k order by k nulls first;
select day, sum(price * qty) from f where day between '2025-01-01' and '2025-01-20' group by day order by day;
select k, sum(price) filter (where qty < 10), count(*) filter (where qty = 60), avg(deep) filter (where deep > 0) from f group by k order by k limit 12;
select date_trunc('month', day) m, sum(case when qty > 25 then price else 0 end), sum(case when k = 3 then 1 end), count(*) from f group by 1 order by 1;
select qty % 7, count(*), sum(k) from f group by 1 order by 1;
select k, round(stddev(price::float8)::numeric, 6), round(var_pop(id::float8)::numeric, 2) from f where k < 5 group by k order by k;
select count(distinct cust), count(distinct k), count(distinct price) from f where qty < 25;
-- The first groups by a total, with ties, and with NULL totals.
select cust, sum(price) from f group by cust order by 2 desc, 1 limit 10;
select cust, sum(price) from f group by cust order by 2, 1 limit 10;
select cust, count(*) from f group by cust order by 2 desc, cust desc limit 10;
select cust, count(*), sum(price) from f where id < 5010 group by cust order by 2 desc, 3, 1 offset 3 limit 5;
select cust, sum(deep) from f where id < 6000 group by cust order by 2 desc, 1 limit 5;
select cust, sum(deep) from f where id < 6000 group by cust order by 2 desc nulls last, 1 limit 5;
select k, sum(price) from f group by k order by 2 desc limit 3;
select cust, sum(none) from f group by cust order by 2 desc, 1 limit 3;
-- Joins.
select d.region, count(*), sum(f.price) from f join d on f.cust = d.id group by d.region order by d.region;
select d.region, count(*), sum(f.price), max(f.day) from f left join d on f.cust = d.id group by d.region order by d.region;
select d.region, count(*), sum(f.price) from f join d on f.cust = d.id where f.qty < 9 and d.id > 70 group by d.region order by 3 desc;
select d.region, count(*) from f left join d on f.cust = d.id and d.rate > 0.5 group by d.region order by d.region;
select count(*), sum(f.qty) from f join d on f.cust = d.id where d.region = 'r2';
-- The other table is read by columns, too, and has rows of all kinds.
alter table d add column more int default 7, add column code char(5) default 'ab', add column big bigint;
insert into d values (null, 'none', 1.5, 8, 'c', 1), (-3, null, null, null, null, null);
update d set big = id * 3000000000, rate = null where id % 100 = 1;
select f.id, d.region, d.rate, d.more, d.big from f join d on d.id = f.cust where f.id between 100 and 60000 and f.k = 5 and f.qty = 3 order by f.id limit 12;
select f.id, d.region, d.code || '|', d.more, length(d.code) from f join d on d.id = f.cust where f.id < 2000 and f.qty = 3 order by f.id desc limit 5;
select f.id, d.id, d.rate from f left join d on d.id = f.cust where f.id % 10007 = 1 order by f.id;
select d.more, count(*), sum(f.qty) from f join d on d.id = f.cust group by d.more order by 1;
select d.big, count(*) from f join d on d.id = f.cust group by d.big order by 1 desc limit 5;
select d.id % 3 m, d.region, count(*) from f join d on d.id = f.cust group by 1, 2 order by 1, 2;
select d.id, sum(f.price) from f join d on d.id = f.cust group by d.id order by 2 desc, 1 limit 4;
begin;
update d set region = 'mine' where id between 10 and 20;
delete from d where id between 30 and 2000;
select d.region, count(*), sum(f.price) from f join d on d.id = f.cust group by d.region order by d.region;
rollback;
select d.region, count(*), sum(f.price) from f join d on d.id = f.cust group by d.region order by d.region;
-- What doesn't fit.
select sum(far), avg(far) from f where id < 40000;
select qty, sum(far) from f group by qty order by qty limit 4;
select sum(far * 4) from f;
select sum(qty * 100000000) from f;
select sum(1000 / (qty - 7)) from f where qty <> 7;
select sum(1000 / (qty - 7)) from f;
-- Changes of the same transaction, and what is left after them.
begin;
update f set price = price + 1 where id between 60000 and 60020;
delete from f where id % 30000 = 1;
insert into f values (200000, '2030-01-01', 9999, 99, 12345.67, 1, null, null, 5);
select count(*), sum(price), max(day), sum(none) from f where id > 5;
select k, count(*), sum(price) from f group by k order by k desc nulls last limit 3;
select cust, sum(price) from f group by cust order by 2 desc, 1 limit 3;
rollback;
select count(*), sum(price), max(day), sum(none) from f where id > 5;
update f set price = price + 1 where id between 60000 and 60020;
delete from f where id % 30000 = 1;
select count(*), sum(price), max(day), sum(none) from f where id > 5;
select k, count(*), sum(price) from f group by k order by k desc nulls last limit 3;
select cust, sum(price) from f group by cust order by 2 desc, 1 limit 3;
-- One thread, and as many as there may be.
set max_parallel_workers_per_gather = 0;
select k, count(*), sum(price), sum(deep) from f group by k order by k limit 5;
select cust, sum(price) from f group by cust order by 2 desc, 1 limit 3;
select d.region, count(*), sum(f.price) from f join d on f.cust = d.id group by d.region order by d.region;
set max_parallel_workers_per_gather = 7;
select k, count(*), sum(price), sum(deep) from f group by k order by k limit 5;
select cust, sum(price) from f group by cust order by 2 desc, 1 limit 3;
select d.region, count(*), sum(f.price) from f join d on f.cust = d.id group by d.region order by d.region;
-- A policy hides rows from their readers.
create role columns_sweep_reader;
grant usage on schema columns_sweep to columns_sweep_reader;
grant select on f to columns_sweep_reader;
alter table f enable row level security;
create policy few on f for select to columns_sweep_reader using (qty < 5);
select count(*), sum(price) from f;
set role columns_sweep_reader;
select count(*), sum(price) from f;
select k, count(*) from f group by k order by k limit 3;
reset role;
drop schema columns_sweep cascade;
drop role columns_sweep_reader;
