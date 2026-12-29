# Performance

Measurements of 0.6.0-alpha on 2026-12-28, and for [data larger than memory](#larger-than-memory) of a build shortly before 0.7.0-alpha on 2026-12-29, beside PostgreSQL 17 and [pgrust](https://github.com/malisper/pgrust) 0.4-beta. The build of 0.6.0 has the code of the release.

## Method

- A cloud machine with 8 virtual cores, 50 GB of memory and a virtual disk. Clients ran on the same machine. The servers ran one after the other, never at the same time.
- All had 4 GB for buffers (`shared_buffers`, `--buffers 524288`) and up to 1,100 connections, everything else at its default. PostgreSQL and pgrust also had `max_wal_size` at 8 GB. rattleDB keeps [row images](mvcc.md#budget-and-reclamation) as well, in up to an eighth of the machine's memory.
- Every commit was synced to disk.
- `pgbench` ran for 8 seconds per line, on a machine that others share, so differences below about 10 % mean nothing.

To find out where a query spends its time on one machine, run it with `max_parallel_workers_per_gather` at 0 and at 7 and compare the processor time of the server, not only the time until the answer: other work on the machine changes the second much more. The first runs after a load don't count, as they [pack the columns](columns.md#packed-arrays).

A change to a loop over packed numbers counts only if it gains on the optimised build, which is the one that ships (`o3` in `crates/rattled/BUILD.bazel`): much of what helps without the optimiser gains nothing with it, or costs time. Measure both versions in turn, several times each, on the same data.

## Where rattleDB is slower

- One client that writes to disk: PostgreSQL does 13 to 32 % more transactions per second. With 16 clients the three are about equal.
- Tables larger than memory: loading 100,000,000 rows takes [longer than with PostgreSQL](#larger-than-memory), and in the first minutes after a start reads are no faster than with the others. The slowest 1 % of reads take about as long as with them.
- Long documents: since 0.7.0 they are stored packed, so loading them takes up to 80 % longer than before and reading them whole about twice as long.
- Of the analytic queries, pgrust answers a count with two filters faster from its columnar tables.

## Transactions

`pgbench` at scale 50 (5,000,000 accounts), transactions per second.

| Workload | Clients | PostgreSQL | pgrust | rattleDB |
|---|---:|---:|---:|---:|
| Read one row | 1 | 8,584 | 10,876 | 40,686 |
| Read one row | 16 | 59,829 | 50,159 | 143,671 |
| Read one row | 64 | 55,674 | 103,681 | 194,313 |
| Read one row | 256 | 42,296 | 86,189 | 159,086 |
| Read one row, prepared | 1 | 19,325 | 17,562 | 36,434 |
| Read one row, prepared | 16 | 92,645 | 56,401 | 190,916 |
| Read one row, prepared | 64 | 91,156 | 114,639 | 187,191 |
| Read one row, prepared | 256 | 60,033 | 89,105 | 169,879 |
| Default (TPC-B) | 1 | 226 | 154 | 200 |
| Default (TPC-B) | 16 | 2,808 | 2,429 | 2,636 |
| Default (TPC-B) | 64 | 5,194 | 5,728 | 8,480 |
| Default (TPC-B) | 256 | 4,726 | 5,513 | 8,275 |
| Default (TPC-B), prepared | 1 | 256 | 181 | 194 |
| Default (TPC-B), prepared | 16 | 2,609 | 2,795 | 2,714 |
| Default (TPC-B), prepared | 64 | 6,067 | 5,768 | 8,578 |
| Default (TPC-B), prepared | 256 | 5,165 | 6,192 | 8,854 |

With all files in memory (`/dev/shm`), where a sync costs nothing, default (TPC-B), prepared, lowest and highest of three rounds:

| Clients | PostgreSQL | pgrust | rattleDB |
|---|---:|---:|---:|
| 1 | 2,562 to 2,799 | 2,639 to 2,786 | 4,124 to 4,313 |
| 16 | 13,202 to 13,843 | 12,168 to 12,486 | 11,759 to 14,101 |
| 64 | 11,517 to 12,880 | 11,412 to 12,760 | 11,774 to 12,908 |

How long clients wait: 64 clients, lowest and highest of four rounds in milliseconds.

| 99 of 100 are faster than | PostgreSQL | pgrust | rattleDB |
|---|---:|---:|---:|
| Default (TPC-B), as many as possible | 41.1 to 51.8 | 42.6 to 44.8 | 11.8 to 17.7 |
| Default (TPC-B), 2,000 per second | 13.5 to 24.5 | 12.2 to 13.5 | 7.3 to 10.4 |
| Read one row, as many as possible | 3.1 to 4.1 | 3.4 to 3.8 | 2.7 to 3.0 |

Of 1,000 reads the slowest took 5.7 to 8.0, 6.2 to 7.0 and 6.5 to 7.9 ms, about the same everywhere.

A `pgbench` transaction cost the server 834, 789 and 480 microseconds of processor time (mean of two runs).

## Analytic queries

Table `f` has 4,000,000 rows, `d` 50,000. Median of five runs in milliseconds, after one that isn't counted. pgrust also ran on tables with its own columnar storage. All servers returned the same results, but for the last digits of the deviation, which change from run to run in PostgreSQL too.

| Query | PostgreSQL | pgrust | pgrust, columnar | rattleDB |
|---|---:|---:|---:|---:|
| Count, sum and average of the whole table | 181 | 26.0 | 13.6 | 0.47 |
| Count with a filter on two columns | 153 | 27.9 | 1.00 | 1.47 |
| Group by a column with 40 values | 285 | 51.8 | 29.1 | 3.06 |
| Range of dates, grouped by day | 245 | 28.0 | 16.6 | 4.10 |
| Top 10 of 50,000 groups by sum | 690 | 154 | 96.2 | 5.74 |
| Join with a small table, grouped | 758 | 73.7 | 38.8 | 10.5 |
| `count(DISTINCT ...)` | 1,137 | 55.5 | 37.2 | 2.29 |
| Group by text, top 10 | 242 | 114 | 5.10 | 0.98 |
| `LIKE '%77%'` | 129 | 41.0 | 1.12 | 0.43 |
| `ORDER BY ... LIMIT 20` | 205 | 29.2 | 8.46 | 2.59 |
| `row_number()` per customer, first 3 | 3,475 | 2,235 | 3,031 | 351 |
| `date_trunc` and `CASE`, grouped by month | 475 | 135 | 92.9 | 4.85 |
| Median | 1,853 | 1,085 | 985 | 40.2 |
| `NOT EXISTS` | 111 | 20.4 | 5.56 | 2.12 |
| `IN` list, minimum, maximum and deviation | 155 | 20.1 | 6.84 | 2.19 |
| rattleDB is times as fast, geometric mean | 99.6 | 19.9 | 6.4 |  |

These figures need tables that fit into the memory for row images. `RATTLEDB_SNAPSHOT_BYTES` [sets the limit](operations.md).

## Connections and loads

|  | PostgreSQL | pgrust | rattleDB |
|---|---:|---:|---:|
| New connections per second, 1 client | 252 | 342 | 1,043 |
| New connections per second, 16 clients | 1,247 | 2,287 | 11,684 |
| `pgbench -i` at scale 50 | 9.8 s | 9.3 s | 3.5 s |
| `COPY` of 5,000,000 rows (489 MB) out | 2.4 s | 1.4 s | 0.9 s |
| `COPY` of the same rows in, no index | 11.2 s | 10.4 s | 4.6 s |
| Memory for each idle connection | 1.1 MB | 1.1 MB | too little to measure |

`COPY` into a table with indexes, in seconds:

| COPY of 5,000,000 rows, two runs | PostgreSQL 17 | pgrust | rattleDB |
|---|---:|---:|---:|
| Keys in rising order | 13.3 to 16.1 s | 9.4 to 10.6 s | 3.2 to 4.1 s |
| Keys in random order | 16.2 to 18.5 s | 14.3 to 15.7 s | 6.6 to 8.3 s |
| Random, two more indexes | 36.8 to 39.1 s | 31.9 to 32.6 s | 12.8 to 13.4 s |
| The second half, into the filled table with all indexes | 23.2 to 27.9 s | 22.3 to 22.8 s | 11.6 to 18.9 s |

## Indexes and changes to whole tables

`CREATE INDEX` on 5,000,000 rows, median of three runs in milliseconds:

| Index on | PostgreSQL | pgrust | rattleDB |
|---|---:|---:|---:|
| int | 1,380 | 1,169 | 483 |
| bigint | 1,437 | 1,107 | 552 |
| text | 2,465 | 2,030 | 1,027 |
| uuid | 1,779 | 1,293 | 808 |
| lower(text) | 2,709 | 2,058 | 1,343 |
| unique, int | 1,375 | 1,178 | 511 |
| primary key | 1,384 | 1,168 | 498 |

Changes to a table of 1,000,000 rows, median of three rounds in seconds:

| | PostgreSQL 17 | pgrust | rattleDB |
|---|---:|---:|---:|
| `UPDATE` of every row to a constant | 8.65 | 8.74 | 1.43 |
| `UPDATE` of every row from another column | 7.38 | 6.42 | 1.06 |
| `UPDATE` of every row, `lower(name)` | 7.90 | 6.28 | 1.13 |
| 100 updates of 10,000 rows each | 8.96 | 6.77 | 2.39 |
| `UPDATE ... FROM` another table | 8.97 | 6.36 | 2.41 |
| Add a column, `DEFAULT random()` | 1.83 | 1.36 | 0.65 |
| Add a column, `DEFAULT gen_random_uuid()` | 2.83 | 1.70 | 0.69 |
| Add a stored generated column | 2.05 | 1.48 | 0.72 |
| Change `int` to `bigint` | 1.90 | 1.55 | 0.83 |
| `SET NOT NULL` | 0.11 | 0.09 | 0.03 |
| `CREATE INDEX` on the filled column | 0.37 | 0.28 | 0.13 |

## Larger than memory

100,000,000 accounts with realistic contents on a machine limited to 8 GB, 64 clients, keys spread evenly. Each run began with nothing in memory and took five minutes. The servers ran in shuffled order, two rounds; the figures are means. Others share the disk: before the runs of the second round it gave 416 to 902 random reads of 8 kB per second.

| | PostgreSQL 17 | pgrust | rattleDB before this work | rattleDB, before 0.7.0 |
|---|---:|---:|---:|---:|
| Reads by key per second | 448 | 573 | 694 | 1,476 |
| The same, last 100 seconds | 520 | 683 | 818 | 2,547 |
| TPC-B transactions per second | 461 | 517 | 603 | 977 |
| The same, last 100 seconds | 462 | 588 | 598 | 1,689 |
| p99 of a read, both rounds | 186, 374 ms | 173, 190 ms | 190, 180 ms | 212, 167 ms |
| p99 of a transaction, both rounds | 270, 292 ms | 207, 235 ms | 186, 186 ms | 184, 328 ms |
| Ready again after `kill -9` | 160, 229 s | 177, 169 s | 20, 18 s | 22, 13 s |
| Size on disk | 23,170 MB | 23,170 MB | | 15,365 MB |
| Loading it, one run | 451 s | 596 s | | 587 s |

The two rounds differ by up to 40 %, so read these as orders of magnitude. The gain comes from [pages kept packed in memory](operations.md#data-larger-than-memory). It grows while memory fills, and it depends on how well the data packs. In the first minutes after a start there is little or none.

No server lost a transaction that it had acknowledged before the `kill -9`.

## Crashes and standbys

| | PostgreSQL 17 | pgrust | rattleDB |
|---|---:|---:|---:|
| Ready again after a crash | 5.2 to 6.7 s | 6.1 to 6.3 s | 2.7 to 2.8 s |
| A standby catches up (764 MB of log, ours 661) | 4.5 to 4.8 s | 6.0 to 7.1 s | 4.1 to 4.6 s |
| Transactions/s while a standby follows | 2,825 to 3,101 | 2,927 to 3,336 | 5,534 to 7,228 |
| The promoted standby takes its first write after | 139 to 235 ms | 146 to 233 ms | 44 to 68 ms |

## Ten minutes of writing

`pgbench` (TPC-B) at scale 50 with 32 clients for 10 minutes, one run:

| | PostgreSQL 17 | pgrust | rattleDB |
|---|---:|---:|---:|
| Transactions per second | 3,960 | 3,530 | 4,921 |
| Slowest and fastest minute | 3,615 to 4,172 | 3,109 to 3,708 | 4,455 to 5,366 |
| Table of accounts and its index afterwards | 759 MB | 759 MB | 635 MB |
| Data directory afterwards, with the log | 3.3 GB | 3.1 GB | 1.7 GB |

The log is part of the last line, and its limit was higher for the other two (`max_wal_size` at 8 GB).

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
