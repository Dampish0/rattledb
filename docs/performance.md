# Performance

Measurements of 0.5.0-alpha on 2026-12-27, beside PostgreSQL 17.12. The build measured has the code of the release.

## Method

- A cloud machine with 8 virtual cores (Xeon, 2.2 GHz), 50 GB of memory and a virtual disk. Clients ran on the same machine. The servers ran one after the other, never at the same time.
- Both had 4 GB for buffers (`shared_buffers`, `--buffers 524288`) and up to 1,100 connections, everything else at its default. PostgreSQL also had `max_wal_size` at 8 GB. rattleDB keeps [row images](mvcc.md#budget-and-reclamation) as well, in up to an eighth of the machine's memory.
- Every commit was synced to disk.
- `pgbench` ran for 8 seconds per line, on a machine that others share, so differences below about 10 % mean nothing.

To find out where a query spends its time on one machine, run it with `max_parallel_workers_per_gather` at 0 and at 7 and compare the processor time of the server, not only the time until the answer: other work on the machine changes the second much more. The first runs after a load don't count, as they [pack the columns](columns.md#packed-arrays).

A change to a loop over packed numbers counts only if it gains on the optimised build, which is the one that ships (`o3` in `crates/rattled/BUILD.bazel`): much of what helps without the optimiser gains nothing with it, or costs time. Measure both versions in turn, several times each, on the same data.

## Analytic queries

Table `f` has 4,000,000 rows, `d` 50,000. Median of five runs in milliseconds, after one that isn't counted. Both servers returned the same results.

| Query | PostgreSQL | rattleDB | Times as fast |
|---|---:|---:|---:|
| Count, sum and average of the whole table | 238 | 22 | 10.9 |
| Count with a filter on two columns | 225 | 21 | 10.5 |
| Group by a column with 40 values | 416 | 29 | 14.3 |
| Range of dates, grouped by day | 309 | 36 | 8.6 |
| Top 10 of 50,000 groups by sum | 1,048 | 58 | 18.0 |
| Join with a small table, grouped | 806 | 86 | 9.4 |
| `count(DISTINCT ...)` | 2,547 | 29 | 87.3 |
| Group by text, top 10 | 367 | 121 | 3.0 |
| `LIKE '%77%'` | 241 | 38 | 6.3 |
| `ORDER BY ... LIMIT 20` | 326 | 48 | 6.8 |
| `row_number()` per customer, first 3 | 5,895 | 1,319 | 4.5 |
| `date_trunc` and `CASE`, grouped by month | 692 | 87 | 8.0 |
| Median | 2,809 | 103 | 27.2 |
| `NOT EXISTS` | 151 | 38 | 4.0 |
| `IN` list, minimum, maximum and deviation | 215 | 49 | 4.4 |
| Geometric mean | | | 9.5 |

These figures need tables that fit into the memory for row images. A database that is larger than that has parts of its images read back from a file: with another 5,000,000 rows in the same cluster, several of these queries took 2 to 10 times as long. `RATTLEDB_SNAPSHOT_BYTES` [sets the limit](operations.md).

## Transactions

`pgbench` at scale 50 (5,000,000 accounts), transactions per second.

| Clients | Workload | PostgreSQL | rattleDB |
|---:|---|---:|---:|
| 1 | Read one row | 9,419 | 17,191 |
| 1 | Read one row, prepared | 16,840 | 14,281 |
| 1 | Default (TPC-B) | 339 | 279 |
| 1 | Default (TPC-B), prepared | 362 | 300 |
| 16 | Read one row | 52,976 | 64,100 |
| 16 | Read one row, prepared | 99,157 | 66,985 |
| 16 | Default (TPC-B) | 3,406 | 2,416 |
| 16 | Default (TPC-B), prepared | 3,567 | 2,326 |
| 64 | Read one row | 53,755 | 71,334 |
| 64 | Read one row, prepared | 91,694 | 71,904 |
| 64 | Default (TPC-B) | 6,059 | 3,262 |
| 64 | Default (TPC-B), prepared | 7,486 | 3,333 |
| 256 | Read one row | 40,754 | 66,535 |
| 256 | Read one row, prepared | 62,970 | 61,341 |
| 256 | Default (TPC-B) | 5,032 | 2,501 |
| 256 | Default (TPC-B), prepared | 5,852 | 2,870 |

## Processor time of small statements

What one statement costs the server, in microseconds of user and system time together, before and after the short way for `INSERT` and the directory of tables ([mvcc.md](mvcc.md)). Median of three to five rounds, in which both builds, made with the same optimiser settings, took turns. The data was in memory, so a sync cost nothing, on a PC (8 of its processors, WSL) that others used at the same time: only differences above about 20 % mean something. These figures can't be compared with those of the machine above.

| Statement, prepared, each its own transaction | Clients | Before | After |
|---|---:|---:|---:|
| `SELECT` by primary key | 1 | 46 | 40 |
| `SELECT` by primary key | 16 | 9 | 9 |
| `UPDATE` by primary key | 1 | 107 | 90 |
| `UPDATE` by primary key | 16 | 66 | 70 |
| `INSERT`, no index | 1 | 97 | 90 |
| `INSERT`, no index | 16 | 57 | 49 |
| `INSERT`, `bigserial` primary key | 1 | 120 | 106 |
| `INSERT`, `bigserial` primary key | 16 | 96 | 86 |
| `INSERT`, no index, 400 other tables | 1 | 213 | 95 |
| `UPDATE` by primary key, 400 other tables | 1 | 213 | 114 |

With one client, a third or more of the time is the session looking for the client's next message instead of sleeping at once. With 16, most of it is waiting for that and for other commits. An `INSERT` with 1,000 rows of `VALUES`, an `INSERT ... SELECT` of 1,000,000 rows and an `UPDATE` or `DELETE` of 100,000 rows cost as much as before.

## Connections and loads

| | PostgreSQL | rattleDB |
|---|---:|---:|
| New connections per second, 1 client | 284 | 1,556 |
| New connections per second, 16 clients | 1,038 | 9,836 |
| `pgbench -i` at scale 50 | 11.2 s | 16.1 s |
| `COPY` of 5,000,000 rows (490 MB) out | 3.6 s | 1.9 s |
| `COPY` of the same rows in | 14.0 s | 16.8 s |

## The queries

```sql
select count(*), sum(qty), avg(price) from f;
select count(*) from f where price > 500 and qty < 10;
select grp, count(*), sum(price) from f group by grp order by grp;
select day, sum(price*qty) from f where day between date '2024-03-01' and date '2024-06-30' group by day order by day;
select cust, sum(price) s from f group by cust order by s desc, cust limit 10;
select d.region, count(*), sum(f.price) from f join d on d.id=f.cust group by d.region order by 1;
select count(distinct cust) from f;
select name, count(*) from f group by name order by 2 desc, 1 limit 10;
select count(*) from f where name like '%77%';
select id, price from f order by price desc, id limit 20;
select count(*) from (select row_number() over (partition by cust order by price desc, id) r from f) x where r<=3;
select date_trunc('month', day) m, sum(case when qty>25 then price else 0 end) from f group by m order by m;
select percentile_cont(0.5) within group (order by price) from f;
select count(*) from d where not exists (select 1 from f where f.cust=d.id and f.qty>48);
select min(price), max(price), stddev(price::float8) from f where grp in (3,5,7);
```

The tables:

```sql
create table f(id int, cust int, grp int, qty int, price numeric(10,2), day date, name text);
create table d(id int, region int);
insert into d select g, g%12 from generate_series(0,49999) g;
insert into f select g, (g::bigint*7919%50000)::int, g%40, g*13%50, (g::bigint*104729%100000)/100.0,
  date '2024-01-01'+g%366, 'n'||(g::bigint*31%2000) from generate_series(1,4000000) g;
vacuum analyze f;
vacuum analyze d;
```
