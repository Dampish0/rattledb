# Changelog

The main changes of each release. The [release pages](https://github.com/Dampish0/rattledb/releases) have the full notes, downloads and test results.

All releases so far are alphas. A newer version opens the data directory of an older one, but not the other way around, so copy the directory before you upgrade.

## [0.7.1-alpha] - 2026-12-29

### Fixed

- `UPDATE ... FROM` and `DELETE ... USING` could skip rows that they should have changed. It happened in 0.7.0 only, if an index of the target begins with the column that is joined, and the target's own conditions leave fewer rows than that index has for the joined values, as in `DELETE FROM m USING g WHERE g.id = m.room AND m.id < 26`. **If you use 0.7.0, upgrade.** The data files are the same.
- `COMMIT` could fail with `XX001` or `02000` after a `DELETE` that took rows from several tables at once: from partitions, or by `ON DELETE CASCADE`. It happened in 0.6.0 and 0.7.0, if one of the tables lost an eighth of its rows or more, and at least 1,000, and another one before it lost less. The transaction was undone, but in most cases the server then refused all statements until it was started again.

### Changed

- A full-text search, or another condition that a GIN or GiST index serves, begins with that index also in a join, if it finds few rows. Before, a query such as "the messages with this word, with their channel and author" tested the text of every row that the join gave.
- A condition that a GIN or GiST index serves is also preferred to a B-tree index that has the order of `ORDER BY ... LIMIT`, if few rows match.
- A join that looks up its rows by an index goes over to one read of the table sooner, if the keys turn out to have many rows each and the query needs all of them.
- `UPDATE ... FROM` and `DELETE ... USING` begin with the changed table if its own conditions find few rows by an index and the other table is joined by its unique key. Before, they first read every row of the other table that its conditions allow.
- "The latest matching row for each row", as in `LEFT JOIN LATERAL (SELECT ... WHERE k = a.k AND day <= a.day ORDER BY day DESC LIMIT 1)`, reads just that row from an index that has the order. Before, all rows of each key were kept and sorted for each row.
- Backward reads of an index in memory begin at the upper bound instead of the end of the index.

The formats on disk are those of 0.7.0.

## [0.7.0-alpha] - 2026-12-29

### Added

- The control file can list the features that a data directory needs. A server that lacks one of them refuses the directory and names it. Until a directory uses such a feature, 0.6.0 can still open it. See [needed features](docs/wal.md#needed-features).
- Once the data files are larger than half of the free memory, pages that leave the buffer pool stay in memory, packed, so the server reads from disk less often. In the background the server loads the indexes in use and then the neighbours of missed pages, at a pace that goes by what this has already spared the sessions. Scans of large tables read ahead. When the data doesn't fit packed quickly, pages are packed more densely: tables took 1.6 to 3.6 times less memory than on disk in our measurements, depending on how much of the rows is random, instead of 1.2 to 2.0 times, and an index of numbers 5.4 instead of 1.9 times. `--packed-pages` turns it off or sets a limit. See [data larger than memory](docs/operations.md#data-larger-than-memory).
- `wal_compression = on` packs the images of pages in the log, which are most of it when changes are scattered. In our measurements the log of such updates and of loads was about 40 % shorter, at the price of processor time. It is off by default, and only a superuser can set it. 0.6.0 can't open a directory any more once it was on, so upgrade standbys before you use it. See [settings](docs/settings.md#wal_compression).

### Changed

- Long `text`, `varchar`, `bytea`, `json` and `jsonb` values, from 2,000 bytes, are stored packed if that saves an eighth. Tables of real documents take about the same room as in PostgreSQL: 1.8 times less for English prose, 2.3 for source text, 2.4 for JSON and 2.8 for HTML in our measurements. The log and the memory for rows shrink with them. `INSERT ... SELECT`, `CREATE TABLE AS`, `UPDATE` of another column and `DELETE` handle such rows without unpacking them, in a fifth to two thirds of the time. In return, loading long documents takes up to 80 % longer and reading them whole about twice as long, and copying long values that can't be packed takes 45 % longer. Short values cost nothing more. Rows of older directories stay as they are until they are written again, and an older server can't open a directory with packed values. `SET STORAGE EXTERNAL` keeps a column's new values unpacked.
- `INSERT ... SELECT` and `CREATE TABLE AS` no longer try to pack long values that didn't get shorter before, such as random bytes. That took half the time in our measurements.
- `length` and `octet_length` of a text column no longer read long values.
- `pg_column_size` of a column shows how much room a long value takes in its table.
- `ALTER TABLE t ADD COLUMN c ...` followed by `UPDATE t SET c = ...` with one value for all rows, such as a constant or `now()`, no longer writes the rows: the value goes to the table's definition. With 2,000,000 rows that took less than 40 ms instead of 1.0 to 1.8 s in our measurements, and next to no log. Rows added since then are updated as before. See [dml](docs/fills.md#the-same-value-in-a-new-column). Once a database has used this, versions before 0.7.0 refuse to open its data directory.
- `UPDATE t SET c = c + 1` and others that give every row of a table a new value, computed from other columns or not, store the new values packed in a file of their own instead of writing the rows. With 2,000,000 rows that took 22 to 41 ms instead of 0.9 to 1.4 s in our measurements, and 8 MB of log instead of 91 to 150 MB. It takes a table of 5,000 rows or more, a column of numbers, dates, times or booleans that is in no index, and nobody else who is writing the table. See [dml](docs/fills.md#new-values-for-a-whole-column). This, too, makes versions before 0.7.0 refuse the data directory.
- A `DELETE` of many rows, from 1,000 and a 64th of the table on, finds them in several threads and takes them away as one block, with one lock for all of them. 1,800,000 of 2,000,000 rows of a table with two indexes took 0.3 to 0.9 s instead of 5.7 to 12.7 s in our measurements, and a sixth of the additional memory. Tables with foreign keys or row triggers, and a `DELETE` with `RETURNING` or `USING`, go row by row as before. See [dml](docs/dml.md#many-rows).
- `INSERT ... SELECT` of many rows writes them as one block, with one lock for all their keys, and several threads encode the rows and sort the keys. 2,000,000 rows into a table with two indexes took 1.4 to 2.2 s instead of 19 to 20 s in our measurements, 1,000,000 rows 0.6 s instead of 3.6 to 3.9 s, and 500,000 rows behind 2,000,000 others 0.8 to 1.1 s instead of 2.3 to 2.6 s. The commit of a large `COPY` or `INSERT ... SELECT` holds up others for a shorter time, since the pages of an index are only logged by then. `RETURNING`, `ON CONFLICT`, `BEFORE ROW` triggers and serializable transactions go row by row as before. See [dml](docs/dml.md#many-rows).
- A long `INSERT ... ON CONFLICT` takes little longer while others commit. Each of their commits cost it a walk over all that it had written so far: 500,000 rows beside eight clients with small updates took 13 to 55 s in our measurements, and now take 1.7 to 2.3 s, against 1.5 to 2.0 s alone. The same goes for other transactions that have written much and then run many statements at READ COMMITTED.
- An `UPDATE` that sets an indexed column of many rows, from 200 or a 64th of the table on, writes the rows and their index entries as one block, and makes a changed index anew if one in 32 of its entries changes. With 2,000,000 rows and two indexes it took 1.2 to 1.8 s for all rows instead of 7.3 to 8.0 s in our measurements, 0.3 to 0.5 s for a tenth instead of 2.9 to 3.4 s, and 1.3 to 1.6 s for new values of the primary key instead of 8.3 to 9.1 s. For all rows it takes a third of the additional memory. While a tenth was updated, the slowest commit of others took 0.1 to 0.3 s instead of 2.3 to 2.5 s. Foreign keys on the column, row triggers and `RETURNING` make it go row by row as before. See [dml](docs/dml.md#many-rows).
- `INSERT`, `COPY` and `UPDATE` of 1,000 to 50,000 rows commit faster when the keys of an index are in no order: several threads change the leaves of the index, each leaf once, and a single statement no longer prepares a copy of them for itself. In a table of 2,000,000 rows with two indexes, 1,000 to 50,000 rows took half to two thirds as long to insert as before in our measurements, and 1,000 to 10,000 rows a third to a half as long to update in an indexed column. An update of 50,000 rows writes 60 % less log and takes between two thirds of the time and a tenth more. See [dml](docs/dml.md#many-rows).
- New indexes on `date`, `time`, `timestamp` and `timestamptz` are a third to a half smaller, and `CREATE INDEX` and `REINDEX` on them take a quarter to a half less time. Existing indexes stay as they are until `REINDEX`. 0.6.0 can't open a directory any more once it has such a new index. See [indexes](docs/indexes.md#short-keys-of-dates-and-times).
- In a database that has outgrown its memory for snapshots, transactions that write are open side by side, and readers don't wait for them. Before, one that had written held up all others until it ended, with every round trip to its client. In our measurements 64 clients got 25,600 to 26,700 TPC-B transactions per second instead of 2,300 to 2,400, with a median of 2 ms instead of 25, and read single rows about nine times as often; one client was 15 to 20 % faster. The data was in the server's memory there. Changes of definitions and very large transactions still have such a database to themselves, and one of two very large ones can end in `40P01`. See [without an image](docs/mvcc.md#snapshots-that-read-the-store).
- Joins ask an index for all of its columns that the condition gives values for, as in `u.site = p.site AND u.id = p.owner` with a primary key on `(site, id)`. They asked for the first one only and tested the rest row by row, which was very slow if that column has few values. In our measurements with 300,000 rows such joins took 2.3 to 11 s and now take 3 to 8 ms. If an index gives more rows than the table has, the join reads the table once instead. `MERGE` asks for all columns too. See [queries](docs/query.md#ctes-and-from).
- Many queries of applications no longer read whole tables. We wrote 276 queries as ORMs send them, over 36 tables with 11.6 million rows. No statistics are needed for any of this. See [queries](docs/query.md#ctes-and-from).
  - `ORDER BY ... LIMIT` over a join, or with sort keys of which an index has only the first, follows that index and stops early: 98 to 480 ms became 0.1 to 1.1 ms.
  - `x IN (SELECT ...)`, `EXISTS` and `(a, b) IN (...)` that find few rows look them up in an index: 220 to 3,000 ms became 0.1 to 2.2 ms.
  - Joins start from the table of which the conditions leave few rows, use partial indexes that the conditions imply, and pass a constant on to the tables that are joined by the same column: 815 ms became 0.2 ms.
  - `UPDATE ... FROM` and `DELETE ... USING` look up the rows to change: 30 to 146 ms became 0.1 to 0.4 ms. `EXPLAIN` shows their joins.
  - Conditions on a sub-query or `WITH` query reach into `UNION`, `GROUP BY`, `DISTINCT` and window functions: 180 ms became 2 ms.
  - `min` and `max` read the end of an index, and `$1 IS NULL OR k = $1` uses an index on `k`.
  - A value that more than a third of a table has is no longer looked up in an index, so counting the rows of the largest customer took 0.4 ms instead of 11.
  - This also holds for a database that is larger than its snapshot memory, and right after a start: the size of a table is estimated there from its file. Transactions that are `SERIALIZABLE` don't get all of it.

  Rows without an `ORDER BY`, and those with equal sort keys, may come in another order than before.
- With more data than memory, a session that reads an index page from disk no longer holds up others that need the pages above it.
- With more data than memory, a commit loads the index pages that its new and old entries belong to before its turn comes. Before, it read those of indexes that aren't unique during its turn, while all other commits waited.
- `rattled` prints the detail and the hint of an error when it can't open a data directory or a base backup fails.

### Fixed

- With `statement_timeout` set, preparing a statement through the extended protocol failed at once with `57014` if the statement before it in the session had started longer ago than the timeout. The same could happen to `Bind` and `Describe`. The time now starts with each message.
- `SELECT ... FROM a, b WHERE ... FOR UPDATE` and its weaker forms made every pair of rows of the listed tables before testing `WHERE`, without counting the memory, so two large tables could use up the server's. They now join as other queries do.
- `FOR UPDATE` in a query whose `FROM` lists a `LATERAL` subquery or a function that uses an earlier item, as in `FROM a, generate_series(1, a.n)`, failed with "no matching function signature".
- `UPDATE` and `DELETE ... WHERE CURRENT OF` could change a wrong row, or none, if the transaction itself had changed, moved or deleted the cursor's row before and then ran a statement such as `INSERT ... RETURNING ctid` or `CREATE ROLE`, or changed more rows than it may keep in memory. With `RATTLEDB_SNAPSHOT_BYTES=0` such a statement wasn't needed. After a `ROLLBACK TO` a savepoint they no longer fail with `40001`. See [queries](docs/query.md#where-current-of).
- In a database that has outgrown its memory for snapshots, a transaction of a few rows held up all readers and writers until it ended if it came after a start, or after a very large commit or rollback. The next statement now makes a snapshot first, and nobody waits.
- A `PREPARE TRANSACTION` that the server refuses, for example because `max_prepared_transactions` is 0, no longer takes the server offline until a restart if the transaction had created a role or a database, or had written in a database that has outgrown its memory for snapshots. No committed data was lost.
- SIGTERM and SIGINT end the sessions of clients, as PostgreSQL's fast shutdown does. Before, a long statement or an open transaction that had written kept the server waiting for ten seconds, and then it exited with status 1 and without a checkpoint. No committed data was lost, but the next start had more to recover.
- The checks and actions of foreign keys run in PostgreSQL's order. If two foreign keys referred to a row, `ON DELETE CASCADE`, `SET NULL` or `SET DEFAULT` of the newer one ran before the check of the older one, so a `DELETE` or `UPDATE` that PostgreSQL refuses could succeed, and one that it allows could fail. With two failing keys the error names the same one as PostgreSQL, and triggers of the tables fire in the same order. See [the order of checks and actions](docs/dml.md#the-order-of-checks-and-actions).
- An `UPDATE`, `DELETE` or `INSERT ... SELECT ... ON CONFLICT` of many rows right after a start no longer holds up the writes of all other sessions until it ends. It waits until the rows are in memory, unless its condition asks for single rows. An `UPDATE` of 2,000,000 rows took 25 s, in which no other session could write, and takes 1.4 to 8 s.
- A `date` that is too late for a `timestamp`, such as `5874897-12-31`, can be compared with a `timestamp` or `timestamptz`, and is later than all of them but `infinity`. It failed with `22008`. The same goes for a `timestamp` beside a `timestamptz` at the ends of their range. `nullif` of a `date` and a `timestamp` returns a `date`.

## [0.6.0-alpha] - 2026-12-29

### Added

- `--socket-dir DIR` lets clients on the same machine connect over a Unix socket, with `local` records and the method `peer` in the access rules. `rdb` and the connection strings of standbys and base backups take it as well. See [operations](docs/operations.md#unix-socket).
- `rdb` also takes the server's address as `-h` and `-p` or as a `postgresql://` URL.

### Changed

- `--shared-reads cpu` saves processor time when many clients read one row by its key again and again with a prepared statement: a few threads read for all of them, instead of a thread that sleeps and wakes up for each read. With 64 to 128 clients on eight processors that takes the server 40 to 47 % less processor time per read, with 200 to 400 about a quarter less. Clients that do nothing but wait for their answers get 4 to 17 % fewer reads per second, and the median read takes 12 to 46 % longer, so it is off by default. See [shared reads](docs/operations.md#shared-reads).
- Rows by a list of keys with a prepared statement, such as `WHERE id = ANY ($1)` or `id IN ($1, $2)`, go a shorter way too. 100 of 1,000,000 rows by one list take the server a bit over half the processor time, 100 that lie together 40 %.
- `SET NOT NULL`, `ADD CHECK`, `VALIDATE CONSTRAINT` and `ADD FOREIGN KEY` test the rows that are there by column and on several threads, and a foreign key with one join instead of a lookup for each row. With 1,000,000 rows, `SET NOT NULL` took 0.5 ms instead of 17 ms in our measurements, a `CHECK` on numbers 0.4 to 0.8 ms instead of 25 to 56 ms, and a foreign key 0.8 ms instead of 550 ms to a table of 1,000 rows and 38 ms instead of 2.9 s to one of 1,000,000. Those who write to the table wait that much less.
- `CREATE INDEX`, `REINDEX` and new primary and unique keys take a quarter to a half of the time: the threads sort the first bytes of the keys instead of whole keys, merge their parts together, and make the pages of the index before the commit holds up others. With 1,000,000 rows in memory, an index on an `int` took 54 ms instead of 186 ms in our measurements, on a text 86 ms instead of 205 ms and on a `uuid` 54 ms instead of 166 ms. The index is the same byte for byte. An index also needs less memory while it is built, so one on a table of about twice as many rows as before holds up only those who write to that table, not every commit of the server.
- Statements on a standby run beside each other and beside the replay of the log, as on a primary. Before, they took turns, a long one held up the replay, and none ran while log was replayed. For that a standby holds its rows in memory as a primary does, within `RATTLEDB_SNAPSHOT_BYTES`.
- A standby that is far behind catches up in about half the time, with less than half the processor time and a quarter of the writes: 807 MB of log took 3.5 s instead of 7.1 s on a disk in our measurements. The sender no longer waits for an answer to each 64 kB, which had held it up most on slower networks.
- After `pg_promote()` a transaction block runs at once, since the server goes on with the images that the standby had. Before, it waited until all rows had been read into memory, 0.5 s to 1 s with 900 MB.
- Conditions joined by `AND` are tested from the cheapest to the dearest, as in PostgreSQL, instead of as written. `WHERE 100 / i > 1 AND j = 5` no longer fails for a row with `i = 0` that has another `j`, and a function with a high `COST` is called only for the rows that the other conditions leave.
- A checkpoint no longer holds up all writers while it writes and syncs the pages. It spreads that work over the time until the next one, and `CHECKPOINT` holds up nobody either.
- Checkpoints come after 1 GB of log instead of 256 MB, which makes small writing transactions 13 to 25 % faster from 16 clients up. A restart after a crash takes longer in return, and `wal/` more disk. The new option `--checkpoint-distance` sets another amount. See [operations](docs/operations.md#checkpoints).
- Transactions that change the same rows no longer wait for each other's sync. A commit that only wrote rows gives up its locks once it is in the log, and whoever goes on from it gets no final answer before it is on disk. With 64 clients that update one row, the server did 16,200 updates per second instead of 630 in our measurements with the data on a disk. Where a sync costs nothing, little changes. See [when locks go](docs/locks.md#when-locks-go).
- A thread prepares the disk space of the log, which commits had to do before. They write about half as much.
- Short transactions that change a few rows hold up others for about a quarter less time while they commit, above all after a checkpoint: the records of whole pages are made before a transaction's turn comes.
- A prepared `SELECT` of one row by its primary key or another unique key, such as `SELECT name FROM users WHERE id = $1`, costs the server less processor time, about half with many clients, and more of them run per second. The same query without a prepared statement gains as much from the fourth time on that a session sends it, whatever the key.
- Reads of one row by its key that a client sends many at a time, prepared in pipeline mode or as simple queries, are looked up together and answered with one system call. 100 at a time take the server about a sixth of the processor time per read, 0.7 instead of 4 µs in our measurements. One at a time they take about a tenth less, as most of that time is the network's.
- Rows by a list of values of a unique key, such as `WHERE id = ANY ($1)` or `id IN (…)`, are looked up together, up to 128 at a time. 100 of 1,000,000 rows by one list take the server about half the processor time.
- An `UPDATE`, `DELETE` or `INSERT` of one row that a session sends again and again with other constants is no longer parsed and planned each time, as was so for `SELECT` already.
- A repeated `INSERT` of one row goes a shorter way too, and looks up a unique key in one descent of the index instead of two. It takes the server about an eighth less processor time without an index and a tenth to a third less with a primary key in our measurements.
- What a small commit costs no longer grows with the number of tables. In a database with 400 tables and 800 indexes, an `INSERT` or `UPDATE` of one row takes about half the processor time.
- `PREPARE` in one message with other statements makes a statement that runs as fast as one prepared by itself. Before, each `EXECUTE` could be taken for a change of definitions.
- Short statements cost the server less processor time, prepared or not, above all by leaving out work for cursors, notifications, deferred checks and other things that the session doesn't use.
- Many clients that write get in each other's way much less. A session that waits for a row no longer looks every 10 ms whether it is free, most statements and row locks no longer queue for one lock of the whole server, and a repeated `UPDATE` or `SELECT` of one row by its key in a transaction goes a shorter way. pgbench's TPC-B costs the server 20 to 50 % less processor time per transaction, and with 256 clients about twice as many of them ran per second in our measurements.
- A transaction of a few short statements costs the server less processor time: an `UPDATE` of one row by its key looks the row up once instead of several times, a `SELECT` by key of a row that the transaction has changed no longer makes an image for it, and a commit seldom needs the lock on the buffer pool before its turn. pgbench's TPC-B takes the server 4 to 8 % less processor time in our measurements, but not more transactions per second.
- `COPY FROM` takes about half the processor time, and loads into a table with a primary key or another unique index no longer look up each key by itself: 2,000,000 rows take 2 s instead of 30 s in our measurements.
- `COPY FROM` of more than 4 MB prepares its rows while the client still sends, writes whole pages that several threads have made, and no longer waits for the disk at every 16 MB of log. 5,000,000 rows (490 MB) into a table without an index took 1.8 s instead of 4.1 s in our measurements, with half the memory, and 2,000,000 rows into one with a primary key 1.8 s instead of 3.0 s. Others that write meanwhile wait about half as long.
- `COPY FROM` of more than 4 MB into a table with indexes: the threads that make its pages also sort the keys and make the undo records of each index, and new leaves behind all others are logged once instead of three times. 5,000,000 rows (490 MB) into a table with a primary key took 1.3 s instead of 2.5 s in our measurements, with two more indexes 1.7 s instead of 5.8 s, both with less memory. Loads into tables without an index are as fast as before.
- `COPY FROM` of more than 4 MB whose keys come in no order keeps the index entries in memory, and sorts and adds them together at the end instead of after every few thousand rows. 5,000,000 rows (490 MB) in random order into a table with a primary key took 8 to 10 s instead of 35 s in our measurements.
- Tables take less memory. Short rows of a snapshot image share buffers, and short index keys need none: with 4,000,000 rows of 100 bytes and an index on an `integer`, a server took 905 MB after a restart instead of 1,116 MB.
- A server that is written to all the time holds much less memory. With 5,000,000 `pgbench` accounts it took 1,271 MB after the load and 1,559 MB after two minutes of transactions from 16 clients, instead of 1,486 MB and 2,907 MB.
- `RATTLEDB_SNAPSHOT_BYTES` counts what images take in memory, and an eighth more for the allocator. It used to count much more for tables with short rows, which went to the scratch file although there was room: of rows with 100 bytes, 1.8 times as many fit now.
- `SELECT pg_promote()` answers at once on a standby with a large database, and the first write to each of its databases no longer waits until the server has read all rows into memory. That happens in the background now, as after a start. A transaction block still waits for it.
- After a crash the server is ready sooner: replaying the log of small commits takes about an eighth of the processor time, and a standby needs about a sixth to catch up. With a small `--buffers`, taking back a large transaction no longer waits for the disk at nearly every row: 0.1 s instead of 6.5 s for 6,000 deleted rows in our measurements.
- A long log is replayed by several threads, after a crash and on a standby. With eight processors a server was ready 0.5 s after a crash instead of 1.7 s in our measurements, with 730 MB of log from 192,000 small transactions, and a standby caught up with as much in about half the time. A standby that is behind also receives the next part of the log while it installs one.
- Arrays of columns are packed for some thousand rows at a time, as small numbers or places in a list of texts, and conditions compare up to 64 of them at once. Counting with conditions, `ORDER BY ... LIMIT`, groups by a text column and `NOT EXISTS` over 4,000,000 rows take less than a fifth of the processor time in our measurements.
- Packed arrays know what their numbers add up to and how many rows have each text. `count`, `sum`, `avg`, `min` and `max` of a whole table, `count(*)` by a text column and `count(*)` with a `LIKE` then hardly look at rows: over 4,000,000 of them the first takes 0.2 ms instead of 17 in our measurements.
- Groups by one column, an expression of one or a column of a joined table are found by one look into an array, and sums, also of products and with `CASE` or `FILTER`, add packed numbers. Such queries take about a third of the processor time.
- Counts, sums, groups by one column and joins with a small table run over packed columns some thousand rows at a time, also with several threads, and `ORDER BY ... LIMIT` by a total picks the first groups before it makes any. Numbers that need three bytes take three instead of four. See [columns](docs/columns.md#sweeps).
- Queries over whole tables that are larger than `RATTLEDB_SNAPSHOT_BYTES` keep the packed columns that they read when the rows go to the scratch file. With an eighth of the memory that 4,000,000 rows need, counts, sums, groups, joins and `ORDER BY ... LIMIT` took 0.4 to 20 ms from the second query on instead of 250 to 500 ms in our measurements, and beside four writers about a quarter of the time. The first query of a column takes as long as before. The columns have an eighth of the budget in memory and beyond that a second scratch file. See [columns](docs/columns.md#when-memory-is-short).
- A subquery that reads the row around it runs once for each different set of values that it reads, not for each row, and totals such as `n > (SELECT avg(n) FROM b WHERE b.k = a.k)` are found for all of them by reading the table once. With 6,000 rows and 7 keys that query takes 2 ms instead of 540 ms. A join whose `ON` has such a subquery no longer compares every pair of rows. See [queries](docs/query.md).
- A schema change in an open transaction no longer stops the other databases of the server. `CREATE EXTENSION`, `DROP VIEW`, `DROP SCHEMA`, `ALTER TYPE` and the like kept every commit in every database waiting until their transaction ended; now they keep their changes to themselves until `COMMIT`, and only their own database waits. Changes of roles and databases still hold up all. See [locking](docs/locks.md#alone-in-the-database).
- `EXPLAIN` shows joins as they run: hash joins, nested loops and lookups in an index with their conditions, the order of the tables, and their aliases. Before, each was a nested loop, and conditions were missing.
- A condition on a computed column of a sub-query in `FROM`, such as `r.c1 IN (1,2)` with `a.x + b.y AS c1`, is tested while the tables inside are joined, so the rows that fail it take no memory.
- What an `EXISTS`, `IN` or `NOT IN` sub-query asks only of the row around it is tested once per row before the sub-query, which then runs once for all rows. A `NOT IN` over a join of 600-row tables took 0.5 ms instead of 197 ms in our measurements.
- `ALTER TABLE` forms that write every row anew are about three to six times faster for tables up to some million rows: `ADD COLUMN` with a volatile default such as `random()` or `gen_random_uuid()` or with a stored generated column, and `ALTER COLUMN ... TYPE`. New rows are made from the bytes of the old ones by several threads, and indexes that don't depend on the column are carried over instead of built again. With 1,000,000 rows and two indexes, a `gen_random_uuid()` column took 0.3 s instead of 1.9 s in our measurements with the data in memory, and `int` to `bigint` 0.25 s instead of 0.9 s, with less memory. With 5,000,000 rows, too many for the memory that a transaction may use beside others there, they took between a quarter and somewhat over half of the time, and still hold up all other commits meanwhile. `gen_random_uuid()` itself is faster too.
- `VACUUM FULL`, `REINDEX` of a table or an index, `CREATE INDEX` and an `ALTER TABLE` that rewrites the table build the new files before they take the writer's place, so commits to other tables go on meanwhile. With two indexes on 2 million rows the longest that a small commit had to wait for `VACUUM FULL` is 0.7 s instead of 6.6 s, for `REINDEX` 0.3 s instead of 3.5 s and for `ALTER TABLE ... TYPE` 0.7 s instead of 5.1 s; part of that comes from the optimised build. A table too large for three quarters of `RATTLEDB_SNAPSHOT_BYTES` still holds up all. `VACUUM FULL` waits only for transactions that have used the table, and commits table by table, as in PostgreSQL.
- An `UPDATE`, `DELETE` or `MERGE` of a large part of a table no longer holds up every commit of the server while it ends, and takes less time. The table and the indexes that change get new files, which are made while others go on. With two indexes, an `UPDATE` of an indexed column in all of 2,000,000 rows takes about 10 s instead of 51 in our measurements, and the longest that a small commit had to wait is 0.3 s instead of 46. A table too large for three quarters of `RATTLEDB_SNAPSHOT_BYTES` still holds up all.
- An `UPDATE` of many rows that changes no key, such as the backfill of a new column, makes the new rows in several threads and writes them as one block. In our measurements with 2,000,000 rows of 100 bytes, a primary key and one more index, `UPDATE t SET c = a * 2` takes 1.8 s instead of 5.1 s and less memory, `UPDATE ... FROM` over a table of the same size 2.8 s instead of 5.4 s, and batches of 10,000 rows by a range of the key 3.3 s instead of 10.3 s in all.
- `WHERE id IN (SELECT ...)` looks the rows up in the index on `id` if the sub-query gives few enough values. A backfill by `WHERE id IN (SELECT id FROM t WHERE c IS NULL LIMIT 10000)` read the whole table for each batch: 200 batches take 4.5 s instead of 72 s.
- A database that has outgrown `RATTLEDB_SNAPSHOT_BYTES` and the scratch file no longer stops when a client leaves a transaction open that has only read. Others go on meanwhile, at every isolation level. A REPEATABLE READ or SERIALIZABLE transaction that pauses for more than 100 ms gets `40001` if others have committed by its next statement. Statements that read no table, such as `SELECT 1`, `SET` or a look at `pg_stat_activity`, wait for nobody there. See [MVCC](docs/mvcc.md#without-an-image).
- In such a database, commits share syncs of the log too, and nobody waits for the disk while others wait for him. Transactions as in TPC-B, with 32 clients on 3,000,000 rows and 32 MB of buffers, ran 4 to 6 times as often per second in our measurements on a PC's disk. As before, no transaction ends with an answer that rests on a commit which isn't on disk yet. Statements that a client sends in one message have their pages read from the disk before they hold up others. See [MVCC](docs/mvcc.md#commits-without-an-image).
- In such a database, statements that look for rows by a key load the pages before their turn comes, and several sessions can read from one table's file at a time. With 32 clients and a table twelve times as large as `--buffers`, three to five times as many reads by key ran per second in our measurements.
- A server whose data doesn't fit into `--buffers` writes faster on a slow disk. A changed page that makes room for another one no longer waits for the reads of the same file, and an insert into a table of more than 64 pages no longer looks for room in old pages while all other writers wait: a thread does that after the first insert that needs a new page, with at most about an eighth of the disk's time. Until it is through, such a table may grow though older pages have room. With 32 clients, 32 MB of buffers and 3 ms for each read from the disk, simulated, transactions as in TPC-B ran about three times as often per second after a start in our measurements (519 and 1,655).

### Fixed

- `pg_current_snapshot()` no longer names a transaction as running when the same statement already sees its rows. That could happen for a moment while the transaction committed.
- A server whose write-ahead log lost its end, by a failing disk or a deleted file, no longer goes on with a mixture of old and new rows. A page that was changed after the end of the log is an error with SQLSTATE `XX001`, and the server says so once in its log. Its hint is to restore a backup. See [the log](docs/wal.md#a-log-that-lost-its-end).
- `CREATE TABLE AS` or `CREATE VIEW` with a column of type `record`, such as `CREATE TABLE t AS SELECT row(1, 2) AS r`, is refused as in PostgreSQL (42P16). In 0.5.0 it left a data directory that the server couldn't open again, with all its databases. This version opens such a directory.
- A `tsvector` with many words, a word over 2,046 bytes, a circle with a negative radius and a very long `tsquery` can be read again after they were stored. Every query of the row failed with `invalid store data`, in 0.5.0 already for a long document with more than 131,072 different words. Rows that 0.5.0 stored are readable again, and PostgreSQL's limits are checked where such values are made.
- Definitions keep the text search configuration that they name. A generated column, index, `CHECK`, default, view, policy or trigger with `to_tsvector('my_config', ...)` looked up the name in each session's `search_path`: another schema's configuration of the same name gave wrong index entries and values, and `CREATE INDEX` on a table with rows, `REINDEX` and `VACUUM FULL` failed with 42704. The configuration can also be renamed and moved now. The same goes for a plain string as the default of a `regclass` or similar column. Indexes and generated columns that 0.5.0 filled under different search paths need a `REINDEX` or an `UPDATE`.
- A domain or view with a `COLLATE` of a schema outside the `search_path` works, instead of failing with `42704`, and definitions print the schema of the collation.
- `plainto_tsquery`, `phraseto_tsquery` and `websearch_to_tsquery` no longer leave out the words behind the 32,768th.
- `ANALYZE` works for tables with large `path`, `polygon`, `tsvector` and `tsquery` values. It failed with `statistics row too large`, and autovacuum with it, so the table had no statistics.
- A procedure that calls itself and commits can no longer end the server: from about 700 calls deep `COMMIT` and `ROLLBACK` give `54001`. In 0.5.0 any user who may create a procedure can stop the server like this.
- PL/pgSQL loops that fill or read a large array take time in proportion to its length. Each `a[i] := x`, `a := a || x` and `a[i]` copied the whole array: 80,000 assignments took 30 s, and 1,000,000 take 0.3 s now.
- A set-returning function with several `OUT` parameters gives all its rows in a select list, not only the first.
- `INSERT`, `UPDATE` and `DELETE ... RETURNING ... INTO` in PL/pgSQL work for columns of the user's own types. They failed with `type with OID ... does not exist`.
- Subscripts of type `bigint` or `numeric` work, as in `a[count(*)]`, and so do assignments of such values to elements of `integer[]` columns.
- `#variable_conflict`, `plpgsql.variable_conflict`, `plpgsql.check_asserts` and assignments to parts of `jsonb` variables work in PL/pgSQL. A name such as `t.id` that means both a field of a variable and a column gives `42702` instead of the variable's value.
- In PL/pgSQL, `WITH ... SELECT INTO` takes the first of several rows, `WHILE` and `LOOP` leave `FOUND` alone, a `FOR` over a query without rows sets its variables to NULL, `r.d[2] := x` works on a row that is still NULL, and a record with fewer or more fields than a row variable can be assigned to it.
- One statement can no longer use up the server's memory, and end it, with a `VALUES` list of millions of rows, a large binary `jsonb` or array parameter, many large arguments in one call or row, `array_fill` of long texts, or endless notices. It fails with `53200` as others do.
- A `regclass`, `regtype` or other object name that a statement stores in a `text` or `varchar` column is stored as the name. `INSERT INTO t SELECT 'orders'::regclass` stored the OID, without an error. The same holds for casts to `varchar(n)` and `char(n)`, `array_to_string`, and what `unnest` makes of an array of them.
- `WITH RECURSIVE` works before `INSERT`, `UPDATE` and `DELETE`. It failed with `relation "x" does not exist`.
- `real` and `double precision` print the same digits as PostgreSQL where two shortest forms read back alike: `8099.03125::real` is `8099.0312`, and `1e23` is `9.999999999999999e+22`.
- Binary parameters of arrays of enums, composite types and domains are read. The bytes themselves were taken for the value: `INSERT INTO t(moods) VALUES ($1)` stored something like `\x000000010000...`, without an error, or failed with `22P03`. Composite values may now have fields of the user's own types, and a field of the wrong type gives 42804 as in PostgreSQL.
- `VACUUM`, `CREATE DATABASE`, `CREATE INDEX CONCURRENTLY` and the like after another statement of the same pipeline give 25001. They ran, and committed what came before them.
- `LOCK TABLE` works in functions, `DO` blocks and queries of several statements. It asked for a transaction block.
- Executing a finished portal of an `INSERT` or another statement without rows again gives 55000, and an `INSERT ... RETURNING` that is fetched in parts reports the rows of the last part. `EXECUTE` of a statement that doesn't exist yet can be parsed. `int2vector` and `oidvector` have a binary form.
- `x = ANY ('...'::text)` and the like, without an array, give 42809 instead of an error about an operator `#any=`.
- `'orders'::regtype` and `to_regtype('orders')` find the row type of a table or view.
- Dates written without separators may be followed by a zone name or a time with an offset, and may have years of five digits. `timetz` input may have a date without a zone.
- A JSON `null` cast to a number or `boolean` gives `22023`, as in PostgreSQL 17, instead of NULL.
- `PREPARE TRANSACTION` after making or removing a large object gives `0A000` and rolls back. It failed with `invalid store data`, and the server then refused every write until a restart.
- `UNION`, `INTERSECT`, `EXCEPT`, `VALUES`, `COALESCE`, `CASE`, `GREATEST`, `LEAST`, `ARRAY[...]` and `USING` over different string types have the type of the first one, as in PostgreSQL, instead of `text`. Blanks at the end of a `char(n)` no longer keep equal values apart in a `UNION`.
- `DECLARE CURSOR` after a write in the same transaction no longer makes all other writers wait until the transaction ends.
- `WHERE ctid = ...`, `ctid IN (...)` and `WHERE CURRENT OF` go straight to the row. They read the whole table for each statement: a loop that updates 8,000 rows through a cursor took 36 s and takes 0.1 s.
- `UPDATE` and `DELETE ... WHERE CURRENT OF` could change another row under `READ COMMITTED`: if other transactions had deleted the cursor's row and inserted one that took its place, the new row was changed. If they had moved the row, nothing was. Now the row itself is found, or none if it was deleted, as in PostgreSQL.
- `INSERT ... ON CONFLICT (id)` no longer waits for another transaction that holds a different unique key of the new row if a row with this `id` exists, as in PostgreSQL.
- Sub-queries and `STABLE` functions in `RETURNING`, `ON CONFLICT DO UPDATE`, `MERGE` actions and policy checks no longer see rows that a `BEFORE` trigger of the same statement wrote to another table, and an `UPDATE`, `DELETE` or `MERGE` no longer finds rows that its `BEFORE STATEMENT` trigger wrote.
- A column of a sub-query in `FROM`, a view or a `WITH` query that nothing reads is no longer computed. It raised errors that PostgreSQL doesn't, and cost time.
- `information_schema.tables`, `views` and `columns` list the system's relations too, and `column_domain_usage` is there.
- Ordinary roles can no longer read the catalogs that PostgreSQL keeps from them, such as `pg_statistic`, `pg_user_mapping`, `pg_hba_file_rules` and `pg_file_settings`. See [roles](docs/roles.md#private-catalogs).
- A foreign key that is `NOT VALID` no longer refuses updates of other columns in old rows without a parent.
- `DROP OPERATOR` is refused while a constraint, default, index, policy, trigger or function uses the operator, and `DROP EXTENSION pg_trgm` no longer counts views that use `<->` or `%` on other types.
- An index or generated column over the text of a row is refused (42P17), as the text of an enum was already.
- `oid`, `name` and `reg*` values keep their type in `min`, `max`, `array_agg`, `lag` and other functions that return their argument, `sum(oid)` is refused, JSON shows them as strings, and `pg_typeof` names domains.
- Definitions and function bodies may name the current database, as in `CREATE FUNCTION db.schema.f()`; `'t'::regclass` finds composite types; and `"char" || text` is ambiguous as in PostgreSQL.
- A transaction that had changed the schema forgot who owns the database once another session had changed a definition, and its next statements could fail with `42501`.
- `COPY ... FROM` with `ON_ERROR ignore` also skips rows with a malformed enum or composite value, and reports a `DEFAULT` marker for a column that has none. A CSV header that nobody compares may have an open quote.
- `INSERT ... ON CONFLICT DO UPDATE` that assigns no key column no longer holds up others who insert rows that refer to the row.
- `ORDER BY ... LIMIT` and aggregates with thousands of expressions keep to the memory limit, and a cancel gets through while a list of thousands of tables is planned.
- An `INSERT` with a `serial` column and `RETURNING ctid` takes one number per row from the sequence. It took two, as the statement ran a second time.
- A write through a view on another view that has an `INSTEAD OF` trigger runs that trigger. It changed the table below directly, past a trigger that may be there to refuse it.
- A long text that is read as `jsonb`, an array, a multirange, a path, a polygon or a `tsvector` is refused with `53200` if its parts would take more memory than a statement may have, in a cast, a parameter or `COPY FROM`; so is a long `json` value or text that a function takes apart. 180 MB of JSON in one `SELECT` could end the server, and so could `to_tsvector` of 40 MB of text.
- `to_tsvector` indexes all words of a document. Those after the first million were left out without a word. A document whose words and positions take more than 1 MB is refused (54000) as in PostgreSQL.
- An error in a transaction block with a savepoint gives up the locks taken since the last savepoint at once. Other sessions waited until the client sent `ROLLBACK TO`.
- An `INSERT` of several rows through a view gives a column the default of the view or the table for `DEFAULT`, not `NULL`, and identity and generated columns can no longer be written through a view, by `INSERT`, `UPDATE`, `MERGE` or `ON CONFLICT`. `ON CONFLICT` with a target on a view with an `INSTEAD OF` trigger is refused (42P10).
- `ROLLBACK` of a `CREATE TABLE AS` or another transaction that wrote very many rows logs what it takes back instead of a whole page for each row. 300,000 rows wrote 2.4 GB of log and could fill the disk.
- `@>`, `<@` and `&&` on arrays, and `@>` and `<@` on `jsonb` arrays, no longer compare each element with each other one. Two arrays of 100,000 numbers took up to 20 s, whatever `statement_timeout` said; now 0.1 s.
- A query with tens of thousands of different aggregates obeys a cancel and `statement_timeout` while it is planned.
- `new.x` in a trigger function, where the table has no column `x`, fails with 42703 as in PostgreSQL.
- `ALTER ROLE ALL SET` and `RESET`, also with `IN DATABASE`, give all roles a setting. See [databases](docs/databases.md).
- A reserved word such as `user` or `table` names a role only in quotes, as in PostgreSQL. `GRANT ... ON ... TO GROUP role` works.
- `information_schema.role_table_grants` shows what `PUBLIC` has to the roles that granted it.

## [0.5.1-alpha] - 2026-12-27

This release closes a hole in row-level security, starts again after a crash that older versions could not recover from, and corrects wrong results.

### Fixed

- A server that stopped during a long commit, after a `CHECKPOINT` or the start of a base backup beside that commit, starts again. It ended with "gap in WAL undo range" if the log had ever been longer than 64 MB. This version also opens a data directory that an older one no longer does for this reason, with all commits in it.
- `=` with a number of more than 16 decimal places, such as `WHERE m = 1.123456789012345678`, finds the rows of a table with some thousand rows or more that have this number. `<>` with such a number no longer leaves out large negative ones.
- A correlated subquery over a table with row-level policies no longer uses rows that it read under an older setting when `set_config` changes one within the statement.
- `MERGE` through a view over a table with row-level policies, for users to whom these policies apply: together with an `INSERT` action it saw and changed rows that the policies hide. It now follows the policies of the table, as `UPDATE` and `DELETE` through a view did already. `MERGE` with `DO NOTHING` that reads no column follows the policies for `SELECT`.
- `MERGE` through a view may assign the same column in two of its actions. It failed with "multiple assignments to same column".
- `UPDATE`, `DELETE` and `MERGE` through a view whose condition calls a function that reads a table work. They failed with "missing store transaction", as did `ATTACH PARTITION` with such a function in the partition key.
- `RIGHT JOIN` and `FULL JOIN` with a function on the right, such as `sales RIGHT JOIN generate_series(1, 31) d ON d = sales.day`, gave wrong rows.
- `BEGIN` or `START TRANSACTION` with an isolation level, `READ ONLY` or `READ WRITE` inside a transaction sets these modes or is refused, as in PostgreSQL. They were ignored, beside the usual warning.
- A table with only restrictive policies shows no rows without testing them, which could fail for the lack of a right that they need.
- `COPY FROM` in text format ends at a `\.` behind the last value of a line, as in PostgreSQL, and refuses one inside a line. It took them as data.

## [0.5.0-alpha] - 2026-12-27

This release is about speed. It includes everything planned for 0.4.0, which was not published on its own.

### Added

- In READ COMMITTED, `CREATE TABLE ... PARTITION OF`, `ATTACH PARTITION`, `DETACH PARTITION` and `DROP TABLE` of a partition no longer hold up every other writer until the transaction ends, only those who use the same partitioned table.
- In READ COMMITTED, `REFRESH MATERIALIZED VIEW` no longer holds up every other writer until the transaction ends. With `CONCURRENTLY` it also lets readers of the view go on, and writes only the rows that changed.
- A query or the input of an `INSERT` that calls a function for its rows, such as `SELECT note(id) FROM t`, no longer holds up every other writer if the function only changes rows. Sub-queries of such a query don't see the function's changes any more, as in PostgreSQL.
- `CREATE INDEX CONCURRENTLY`, `DROP INDEX CONCURRENTLY` and `CREATE INDEX` on larger tables with wide rows no longer hold up writers of other tables.
- Several threads read large tables for one query, find the matches of a hash join and count distinct values, within `max_parallel_workers_per_gather` and `max_parallel_workers`.
- In READ COMMITTED, `ALTER TABLE`, `DROP TABLE`, `TRUNCATE` and `CREATE INDEX` on ordinary tables, temporary tables, and `DO`, `CALL` and functions that only change rows no longer hold up every other writer until the transaction ends, only those who use the same tables.
- `pg_dump` works while other sessions write, and `pg_dump -j` works.
- All 15 predefined roles of PostgreSQL 17, and `COPY` and the file functions on the server's files.
- The types `pg_lsn`, `xid8`, `pg_snapshot` and `"char"`, and row types as column types.
- Client encodings with one byte per character, among them `WIN1252`, which `psql` on Windows asks for.
- Every number template in `to_char` and `to_number`, the date methods of SQL/JSON paths, and functions behind casts and operators by name, such as `date(created_at)`.

### Changed

- Transactions that commit at the same time share one write to disk, and most of the work of a commit no longer happens one after the other. One session installs the changes of several that wait, and on disks that do several writes at once as fast as one, a commit no longer waits for the end of the previous write.
- Updates and inserts of single rows in large tables cost the server less processor time, above all with many clients at once.
- Filters, groups and the common aggregates over one table are computed column by column, on arrays that stay in memory with the rows they were made from: 5 to 30 times faster in our measurements for most such queries.
- That includes expressions: arithmetic, `CASE`, `COALESCE`, `date_trunc`, `extract`, functions of one column with few different values, `FILTER`, and the variance and deviation of `double precision`. A sub-query that doesn't depend on the row counts as a constant.
- So are `ORDER BY ... LIMIT`, percentiles, sums of `numeric` columns without a declared scale, `length`, expressions of several columns, `row_number()`, `rank()` and `dense_rank()` as the only window function of a query on one table, and groups over a join of two tables on a unique whole number: 2 to 30 times faster in our measurements. A query that asks for `r <= 3` around `row_number()` gets no more rows than that of each partition.
- The server answers right after a start, also with large databases (10 to 20 ms with 6 million rows). It used to read all rows first, 2 to 3 seconds for 6 million of them. Now it reads them in the background, with several threads. Until that is done, statements run one after the other and `BEGIN` waits.
- `count(DISTINCT x)`, `LIKE` and `IN` on text columns, and the subqueries of `EXISTS` and `IN` on whole numbers work on the same arrays: 2 to 10 times faster in our measurements. So do queries with very many groups, whose first ones by a sum or count are found without making the others. A percentile of many values takes about 40 % less.
- Small commits write much less to the log: checkpoints come after 256 MiB of it instead of 16 MiB, so the whole-page copies that follow each one are rare. Recovery after a crash reads more log, but handles each record several times faster.
- Scans decode only the columns that a query reads, and test the filter before the rest of a row.
- `ORDER BY ... LIMIT` keeps only the rows that can still be among the first.
- Joins of many rows hash the keys instead of looking up each one in the index, and pass their rows on without collecting them. Of the side that waits, which is the smaller one of an inner join, they keep only the columns that matter, and several threads read it.
- Long ranges of an index are read faster and by several threads, or the whole table is read where that takes less time.
- Sorting for window functions, `LIKE`, `count(DISTINCT ...)`, `GROUP BY` and sums of `numeric` are faster and need less memory.
- `ALTER TABLE ... ADD COLUMN` with a constant or stable default no longer writes the table's rows again.
- An `UPDATE` leaves the entries of an index alone whose key it doesn't change.
- A prepared statement keeps its plan until a definition, a setting, the user or the search path changes, and reading requests from the client takes fewer system calls.
- Small statements, such as a read or an update by primary key, cost the server less: what the parameters say is looked up once and not for every message, and a change of a row checks its page faster.
- Many clients that read at the same time no longer wait for each other: a query finds the newest committed state without the one lock that all statements of a database took.
- A simple query that a session repeats with other constants, such as `SELECT name FROM users WHERE id = 17`, keeps its plan like a prepared statement and costs the server about half. Clients that send their next statement at once are answered faster, and sessions that only read no longer wait for each other's locks.
- A partial index also serves a prepared statement whose parameter has the value that its predicate asks for.
- `INSERT ... VALUES` with many rows, `INSERT ... SELECT` and `COPY` write their rows and index entries together, and long `VALUES` lists are parsed faster.
- Grouping, hash joins, window functions, `ORDER BY ... LIMIT` and `min` and `max` of text take a third to a half less processor time.
- `EXISTS`, `NOT EXISTS` and `IN` over a sub-query that asks for equal values look each row up in a set of them, with several threads for a large table.
- Large tables of inner joins are joined in the order that promises the least work, also with explicit `JOIN ... ON`, if the query groups or sorts the rows.
- Joins and sub-queries that compare an `integer` with a `bigint` or `smallint` hash the values like those of one type, instead of comparing each pair.
- A function in SQL that is one query keeps its plan for the session, and one that is one simple expression becomes part of the query that calls it.
- Calls of PL/pgSQL functions, row triggers and longer functions in SQL cost several times less, and so do loops, assignments and conditions in PL/pgSQL. Functions in SQL with several statements keep their plans too.
- Large loads are faster: a `COPY` that needs the serialized path moves there early and writes its rows together there too, `CREATE INDEX` and `ADD PRIMARY KEY` read only the key's columns and encode each key once, `ANALYZE` decodes only the rows of its sample, and the log no longer waits for the disk every 4 MB.
- Connecting costs the server less, most of all when many clients connect at once, since the threads of ended sessions serve the next ones. A session that has been idle for 5 seconds gives back the memory that large results left behind, and an idle one that listens to a channel no longer wakes up a hundred times a second.
- Loading and unloading use several threads: `COPY FROM` and `CREATE INDEX` take about half as long as before, and so does `COPY TO`, which sends a table's rows while it reads them instead of collecting them in memory first. `max_parallel_maintenance_workers` now limits the threads that build an index.
- `VACUUM` and `VACUUM ANALYZE` run beside writers and take a fraction of the time. `VACUUM FULL` still holds writers off.
- A large `COPY` or `INSERT ... SELECT` holds other sessions' commits up for about 10 to 25 ms instead of 100 or more, since most of its work is done before its turn comes.
- `TRUNCATE` and the forms of `ALTER TABLE` that write every row take a fraction of the time, since the table gets a new file. `DELETE` of many rows is several times faster.
- `ADD CHECK`, `SET NOT NULL` and loads into a table with CHECK constraints are several times faster.
- Queries on the system catalogs read only the rows they need.
- Joins on computed values look up equal values instead of comparing every pair of rows.
- Indexes and partition pruning work with expressions that have one value for the whole query, such as `$1 + 1` or `now() - interval '1 day'`.
- Text search reads long documents in linear time: 17,000 words took over 10 s, now 0.1 s.
- A transaction that adds many rows to a table with a primary key no longer slows down with every commit of other sessions: `COPY` of 10,000 rows beside one busy writer took 40 s.

### Fixed

- `CHECKPOINT` shortens recovery. It counted itself as an open transaction, so recovery still started where it did before, while the next automatic checkpoint came later. It also no longer waits for other sessions' open transactions.
- A standby follows checkpoints that the primary takes while a transaction is open. One `CHECKPOINT` on the primary, or an automatic one at such a moment, stopped a streaming standby with `invalid store data`, and it didn't recover.
- A PL/pgSQL function that compares a column with `now()`, `current_setting(...)` or a similar function in `WHERE` uses the present value in every call. Within a session it kept the one from its first call.
- Schema changes get their turn beside many writers. `ALTER TABLE` and similar commands could wait for 30 seconds and longer while other sessions kept writing.
- Two sessions that inserted conflicting values at the same moment could both commit under an exclusion constraint.
- `pg_dump` works in a database with `pg_stat_statements`, and writes `CREATE EXTENSION` instead of each function and type of the extension. Its dumps of indexes with `pg_trgm`'s operator classes and of configurations with `unaccent` restore.
- A sub-query or stable function in a later row of `INSERT ... VALUES` no longer sees the rows that the same statement inserted before it.
- A grouping set made of an expression, such as `GROUPING SETS ((k), (k % 2))`, shows that expression's value. It came out as NULL when a column in it was a key of another set.
- A row-level security policy can query its own table in `WITH CHECK`.
- `age(xid)`, which `vacuumdb --min-xid-age` and monitoring tools call, and `pg_lsn('0/0')`.
- `ALTER TABLE ... DROP COLUMN ... CASCADE` also drops what depends on the generated columns made of that column.
- A domain whose `CHECK` or `DEFAULT` uses a user-defined operator works after a restart.
- Columns of a domain type keep it in views and `CREATE TABLE AS`.
- `WHERE kind = 'n' AND val::int > 2` no longer fails on a row whose `kind` is NULL: like PostgreSQL, a condition stops at the first part that isn't true. The same goes for `ON`, `HAVING`, `WHEN` and policies.
- `min` and `max` of an enum.
- A primary key in some grouping sets but not in all of them no longer lets a query use the table's other columns ungrouped.

## [0.3.0-alpha] - 2026-12-26

### Added

- The `xml` type, the SQL/XML functions and XPath 1.0.
- The `ltree` extension.
- Binary `COPY`, the remaining `COPY` options except files on the server, and `COPY FROM ... WHERE`.
- `LIKE ANY (...)`, `ILIKE ALL (...)`, and functions called as `database.schema.name(...)`.
- `ADD` and `DROP ATTRIBUTE` on composite types in use, and `name[]` arrays.

### Fixed

- A database could refuse to open after a restart when a definition used certain types or operators. This version also opens directories affected by that.
- Wrong results from operators written before their operand, such as `@ -5 - 3`.
- Wrong results from `to_char`, `to_date` and `to_timestamp` with templates such as `Q`, `WW` or `IYYY`.
- False `deadlock detected` errors in transactions with advisory locks.

### Known problems

- `pg_dump` can stop with `40001` while other sessions write, and `pg_dump -j` can hang then. Take dumps while nothing writes, or use `pg_basebackup`.
- A domain whose `CHECK` uses a user-defined operator raises an error after a restart.

## [0.2.0-alpha] - 2026-12-25

### Added

- Table partitioning, inheritance, unlogged tables and large objects.
- `MERGE`, cursors, two-phase commit, and `COMMIT` in procedures and `DO` blocks.
- Transition tables, constraint triggers and event triggers.
- Geometric types, `money`, bit strings and user-defined ranges.
- `CREATE RULE`, BRIN and SP-GiST indexes.
- Full-text search, the SQL/JSON functions and `JSON_TABLE`.
- Ten more extensions, among them `citext`, `hstore`, `pg_trgm` and `pgcrypto`.
- Automatic `ANALYZE`, and a memory limit per statement.

### Fixed

- A duplicate enum key could stop all writes until the server was restarted.
- Deferred foreign keys didn't check rows written by functions. Drop and add such constraints again after the upgrade to check existing rows.

## [0.1.0-alpha] - 2026-12-21

The first public release: the PostgreSQL 17 protocol, transactions with crash recovery, B-tree, hash, GIN and GiST indexes, streaming replication, point-in-time recovery, roles, row-level security and PL/pgSQL.

[0.7.1-alpha]: https://github.com/Dampish0/rattledb/releases/tag/v0.7.1-alpha
[0.7.0-alpha]: https://github.com/Dampish0/rattledb/releases/tag/v0.7.0-alpha
[0.6.0-alpha]: https://github.com/Dampish0/rattledb/releases/tag/v0.6.0-alpha
[0.5.1-alpha]: https://github.com/Dampish0/rattledb/releases/tag/v0.5.1-alpha
[0.5.0-alpha]: https://github.com/Dampish0/rattledb/releases/tag/v0.5.0-alpha
[0.3.0-alpha]: https://github.com/Dampish0/rattledb/releases/tag/v0.3.0-alpha
[0.2.0-alpha]: https://github.com/Dampish0/rattledb/releases/tag/v0.2.0-alpha
[0.1.0-alpha]: https://github.com/Dampish0/rattledb/releases/tag/v0.1.0-alpha
