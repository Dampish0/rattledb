# Parallel scans and joins

A query over one large table reads it with several threads
(`crates/engine/src/query/parallel.rs`). Each thread takes a part of the
table and does all that the query does with a row: it tests it, adds it to a
group, or makes a row of the result. The results are then put together
(`query/sink.rs`).

An aggregate reads its argument where the row has it, and copies it only to
keep it, as `max` does with a new greatest value. The groups are in a hash
table of their own (`Groups`), whose hash function starts from random numbers
that no client can know.

A hash join is divided by its left table: the right one becomes a hash table
that all threads share, itself read by several threads if it is large, and
each thread finds the matches of its part of the left one. With
more tables, a thread takes each row of the first one through all the joins.
That needs hash tables for all of them, so it isn't done where looking the
rows up in an index is less work. An inner join of a small left table, or of a
few rows of one, with a large right one is divided by the right one instead.

A long range of an index is read by the session's thread, which only collects
the places of the rows; the threads then read a part of the rows each. If the
range has more than a quarter of the table's rows, the whole table is read
instead, and the rows come in the table's order (`access.rs` `Path::settle`).
The same goes for one value that more than a third of the rows have, by a sample
of 64 of them.

A query that needs only packed numbers is a [sweep](columns.md#sweeps). It takes
so little time that waking a thread matters: its helpers are threads that rest
for two seconds between queries, and the session's own thread starts at once. Each takes the
next few thousand rows as soon as it is done with the last ones, so one that
comes late or is slow holds up nobody.

## Results

They are the same as with one thread, down to the order of rows without an
ORDER BY and to the row whose error is reported: the parts are put together in
the table's order, and if several fail, the first part's error counts. Only
sums, averages and statistics of `real` and `double precision` columns can
differ in their last digits, as with PostgreSQL's parallel plans. That large
tables may be [joined in another order](query.md) has nothing to do with the
threads.

## When

| Rows, by estimate | Threads besides the session's own |
|---|---|
| under 20,000 | 0 |
| from 20,000 | 1 |
| from 60,000 | 2 |
| three times as many | one more |

`max_parallel_workers_per_gather` (2 by default) limits the threads of one
query, and `max_parallel_workers` (8) those of the whole server; 0 turns them
off. A table's `parallel_workers` storage parameter replaces the numbers above,
but not the limits. There are never more threads than cores. If no thread is
free, the session reads the table alone.

Before a query of one table is divided that may need [no rows at all](columns.md#packed-arrays), such as `SELECT count(*), sum(x) FROM t`,
the session's thread tries that alone. It gives up after 40,000 rows that it had to
read, and then the threads begin from the start.

COPY and the commit of many rows use the same settings
([protocol.md](protocol.md), [mvcc.md](mvcc.md)). The queries with
which [ALTER TABLE](dml.md#constraints) tests the rows that are there run like
any other. CREATE INDEX, ADD PRIMARY KEY
and UNIQUE read the table in parts by the table above and sort the keys of each
part. Then the threads merge the parts, each between two keys of its own.
`max_parallel_maintenance_workers` (2) takes the place of
`max_parallel_workers_per_gather`. An index over an expression that calls a
function other than a built-in one is read and sorted by one thread, and so is one
whose keys have no room in the memory for write sets ([locks.md](locks.md)).
The index is the same page by page, however many threads there are. Its leaves are
made in parts at the commit, before it holds up others.

A query is read in parts if

- the table that is divided is a stored one: not a partitioned, inherited,
  temporary or system table;
- it is read sequentially or by a range of a B-tree index, whose rows count
  twice in the table above, and not in the index's order. SERIALIZABLE reads
  such a range with one thread;
- it can't stop early: a LIMIT needs an ORDER BY or a group;
- its aggregates are `count`, `sum`, `avg`, `min`, `max`, `bool_and`, `bool_or`,
  `every`, `any_value`, the variances, standard deviations and regression
  functions, or `bit_and`, `bit_or` and `bit_xor`, without ORDER BY, and with DISTINCT
  only `count`, `min`, `max`, `bool_and`, `bool_or` and `every`;
- the expressions evaluated per row use operators and common functions on
  numbers, texts, dates, times, UUIDs, JSON and arrays of them. A sub-query, a
  user-defined function or type, and a volatile function keep it on one thread.
  In the WHERE of a query over one table, `EXISTS`, `NOT EXISTS`, `IN` and
  `NOT IN` over one table that isn't larger don't: the session's thread
  collects their values first, and each thread looks its rows up in them
  (`correlated.rs` `answered`).

Window functions, HAVING, DISTINCT and the final sort run on the session's
thread after the scan. Each part sorts its own rows, also for the first window,
so little is left to do. Rows of a joined table that wait for their matches keep
only the columns that the query still needs.

## Isolation

All threads read the committed image that the session's statement reads, with
the transaction's own changes in it. No thread but the session's writes
anything or takes a lock. In SERIALIZABLE the whole table counts as read, as
with a sequential scan. Cancelling the query or a timeout stops all of them.

The [memory limit](query.md#memory) of a statement is for all its threads
together.

`EXPLAIN` doesn't show the threads. Each scan counts once in
`pg_stat_user_tables`.
