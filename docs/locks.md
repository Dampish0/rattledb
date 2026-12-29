# Transaction locks

On a snapshot-enabled primary, plain DML executes against a
[private image](mvcc.md) (see "What runs privately" below). A
transaction can hold locks while idle
between messages. COMMIT releases them when the decision is in the log, and
answers when it is on disk ([below](#when-locks-go)). Synchronous replication
waits come afterward.
ROLLBACK and disconnect release them without installing private edits.

## SQL

```sql
BEGIN;
SET lock_timeout = '500ms';
SELECT id FROM jobs ORDER BY id LIMIT 1 FOR UPDATE SKIP LOCKED;
-- Process the returned job and delete it in this transaction.
COMMIT;
```

All four strengths accept OF with a list of table names or aliases,
NOWAIT or SKIP LOCKED. Use a separate clause for each strength.
The following table shows which requests must wait for another owner.

| Requested | KEY SHARE | SHARE | NO KEY UPDATE | UPDATE |
|---|---|---|---|---|
| KEY SHARE | | | | wait |
| SHARE | | | wait | wait |
| NO KEY UPDATE | | wait | wait | wait |
| UPDATE | wait | wait | wait | wait |

DELETE and updates targeting columns of eligible unique keys take
UPDATE. Other updates take NO KEY UPDATE. Foreign key probes take
KEY SHARE on a matching parent. Unique index keys are reserved in
encoded order for each changed row, including released keys. NULLs
participate only for NULLS NOT DISTINCT. Once a reservation is granted,
the check uses the latest committed owner plus the transaction's
own edits. Deferred constraints are validated before claiming the
installer so conflicting parents can still commit or roll back. A
duplicate raises `23505`. Missing parents and referenced
deletes raise `23503`.

LOCK TABLE supports PostgreSQL's eight table modes and NOWAIT in
explicit transactions. The default is ACCESS EXCLUSIVE. Ordinary
scans request ACCESS SHARE, locking scans ROW SHARE and modifications
ROW EXCLUSIVE. Making [new objects](#new-objects) and [changing a
table](#changing-a-table) keep out only those who need the same name or
table. Other schema changes take a coarse database-wide lock: a transaction
that made one keeps out every other session's queries until it ends. One
that only created functions or extensions, set comments or ran serialized code lets
READ COMMITTED and read-only queries go on, on the committed
definitions, but no writers and no other schema changes, even of
unrelated objects, where PostgreSQL lets them go on.
Serialized operations exclude private writers before claiming the
physical installer. SERIALIZABLE runs on snapshots and private write
sets with predicate-locking [SSI](mvcc.md#serializable-snapshot-isolation),
only taking the installer lease when a statement falls back to the
serialized path.

## New objects

These stay private to their transaction until COMMIT, while other sessions
read, write and make their own objects:

- CREATE TABLE, CREATE TABLE AS, CREATE VIEW, CREATE SEQUENCE, CREATE SCHEMA,
  CREATE TYPE (enum, composite, range or domain), CREATE FUNCTION, PROCEDURE
  and AGGREGATE;
- CREATE INDEX, ALTER TABLE, DROP TABLE and DROP INDEX on tables that the same
  transaction made, and all its writes to them;
- CREATE TRIGGER, POLICY and RULE, ENABLE ROW LEVEL SECURITY and ALTER ...
  OWNER on a table, function, sequence or schema that the same transaction
  made. A trigger's function may be older;
- CREATE OR REPLACE FUNCTION and VIEW, COMMENT ON and GRANT or REVOKE on any
  object, older ones too.

The last group changes what others have. They see it from their next
statement after the COMMIT, a REVOKE and a replaced function included; a
running statement ends with what it began with. A REPEATABLE READ
transaction keeps its definitions, so its next write gets `40001`.

A second change of the same object waits for the first transaction:

- COMMENT and CREATE OR REPLACE VIEW then run on its result (REPEATABLE
  READ: `40001`);
- CREATE OR REPLACE FUNCTION, GRANT and REVOKE raise `XX000` "tuple
  concurrently updated", as PostgreSQL. All grants on one object are one
  record, so this also holds for different rights or roles. Grants on
  different objects don't wait.

Two transactions that make two views refer to each other this way both commit,
as in PostgreSQL. Queries of them raise `54001`, not `42P17`.

They need the serialized path after all when they refer to an older table
by INHERITS or by OWNED BY, when the database has event
triggers, in SERIALIZABLE, and for replaced objects other than functions and
views. In REPEATABLE READ so do a foreign key to an older
table and a partition of one.

A name that another open transaction is defining makes the second one wait,
in the usual ways (`lock_timeout`, deadlock detection). A function's name
counts with its argument types, so overloads don't wait for each other. If
the first commits, the statement runs again and reports the name as taken:
`42P07`, `42710` or `42723`, or with IF NOT EXISTS the notice, where
PostgreSQL raises `23505` on a catalog index. REPEATABLE READ raises `40001`.
Definitions with other names that are committed meanwhile don't matter to
either.

## Temporary objects

A temporary table, view or sequence is the session's own, so making, changing,
emptying, analyzing, reindexing, clustering or dropping it keeps nobody waiting,
and nobody's commit gets in its way. This holds at every isolation level, for `ON COMMIT`,
`CREATE TEMP TABLE ... AS`, `DISCARD TEMP`, and inside functions and DO blocks
that otherwise only change rows. Code that mentions a temporary object and then
changes a permanent definition runs twice; the first run is discarded. It takes the serialized path

- when a stored definition names a temporary sequence, for all but CREATE;
- when DROP ... CASCADE also reaches a permanent object;
- when a routine does it that a query calls while it goes through rows;
- in a database with event triggers;
- for VACUUM of a temporary table, and for GRANT and COMMENT on one.

## Changing a table

A READ COMMITTED transaction also changes a table that others use. It takes
the lock that PostgreSQL takes, on that table only, and keeps it until it
ends or rolls back to a savepoint before it:

| Statement | Lock |
|---|---|
| ALTER TABLE, DROP TABLE, TRUNCATE, DROP INDEX (with CONCURRENTLY too), policies, rules, DROP and RENAME TRIGGER | ACCESS EXCLUSIVE |
| CREATE TRIGGER, ENABLE and DISABLE TRIGGER, the table that a new foreign key refers to | SHARE ROW EXCLUSIVE |
| CREATE INDEX, with CONCURRENTLY too | SHARE |
| CREATE TABLE ... PARTITION OF, DETACH PARTITION, DROP TABLE of a partition | ACCESS EXCLUSIVE on the partitioned table, and on the partition that goes |
| REFRESH MATERIALIZED VIEW | ACCESS EXCLUSIVE on the materialized view, with CONCURRENTLY EXCLUSIVE |
| ATTACH PARTITION | SHARE UPDATE EXCLUSIVE on the partitioned table, ACCESS EXCLUSIVE on the new partition and those below it |

A new partition also locks the default partition (ACCESS EXCLUSIVE), whose
rows it checks, and the tables that the partitioned table's foreign keys refer
to (SHARE ROW EXCLUSIVE). Statements that change rows of a partitioned table
lock the partitions where such rows can be (ROW EXCLUSIVE), and INSERT the one
that the row belongs to. So beside an open ATTACH PARTITION all of them go on,
unless they need the default partition.

Everybody else reads, writes and migrates other tables meanwhile. A statement
that waited for the table runs again on the new definition, a COPY too.
Differences from PostgreSQL:

- some forms of ALTER TABLE take a weaker lock there (SET STATISTICS,
  VALIDATE CONSTRAINT, ADD FOREIGN KEY), and there two sessions can create
  indexes on one table at once, which happens one after the other here;
- CREATE INDEX CONCURRENTLY and DROP INDEX CONCURRENTLY let others go on writing
  the table there, and wait for older snapshots. Here they take the lock of the
  plain form, so writers of that table wait until the index is there;
- a statement that waited for a change of the partitions starts over with the
  new ones. PostgreSQL's keeps those that it began with after an ATTACH
  PARTITION: an INSERT that waited for the default partition raises `23514`,
  and an UPDATE misses the rows that came with the new partition or moved to it;
- a REFRESH that waited for another change of the materialized view reads what
  has been committed by the time it goes on, where PostgreSQL's reads what had
  been when it began to wait;
- a query locks all partitions, where PostgreSQL leaves out those that the
  condition excludes. So it waits for a transaction that attached a partition
  to a table with a default partition;
- GRANT and COMMENT ON a table wait for an open change of it;
- a REPEATABLE READ transaction that writes to a table which was changed since
  its snapshot gets `40001`. It can go on reading the table as it was, and
  writing others.

These changes need [the database to themselves](#alone-in-the-database): in REPEATABLE READ and
SERIALIZABLE; of partitioned tables and partitions, other than which partitions
there are; of parents and children of INHERITS, views, and tables that a view reads; ALTER TABLE ... OWNER, SET LOGGED and
SET TABLESPACE; TRUNCATE ... RESTART IDENTITY; REINDEX of a partitioned table, a schema or a database; a rewrite of a table too
big for the private write set (see below), or an index whose keys are; DROP ... CASCADE and other changes that reach further objects;
a REFRESH without CONCURRENTLY of a materialized view that is too big for it;
and any change in a database with event triggers. Triggers, policies and rules
on such tables, ALTER and DROP of other objects, ALTER ... OWNER of older
objects, default privileges, grants on databases and large objects, grants of
roles, comments on roles, databases, extensions, large objects and event
triggers, and CREATE OPERATOR, CAST and COLLATION need it too. Two
transactions that have each made or changed something and then get to such a
statement cannot both go on, even in different schemas: one gets `40P01`,
where PostgreSQL runs both. Run it again, or start with that statement.

PREPARE TRANSACTION refuses these changes (`0A000`), as other DDL, but not
TRUNCATE.

## What runs privately

Private execution covers plain INSERT, UPDATE and DELETE (including
RETURNING and FROM/USING sources), INSERT ... ON CONFLICT, `nextval`,
`setval` and serial or identity defaults, [MERGE](dml.md#merge), [COPY
FROM](#copy-from), SELECT with a locking clause, LOCK TABLE, and foreign key
and unique checks on those statements. The same holds when they write a
partitioned table or go through an updatable view, which locks the row of
the table below, when they fire triggers, and for the referential actions
(CASCADE, SET NULL, SET DEFAULT) they cause. So do [DO, CALL and functions
that write](#code-that-writes), also if a query calls them for its rows. So do
`REINDEX TABLE`, `REINDEX INDEX` and `VACUUM FULL` of a table that isn't
partitioned. REINDEX first waits for whoever changes the table or made an
index of it, while others can read it, and then takes the whole table;
PostgreSQL takes only the indexes and goes past a new index of an open transaction.

### Alone in the database

Every other write waits for the open writers of its database, and keeps out
others until its transaction ends. That is DDL other than what [New
objects](#new-objects) and [Changing a table](#changing-a-table) list, such as
CREATE EXTENSION, DROP VIEW, DROP SCHEMA, ALTER TYPE or CLUSTER; an UPDATE,
DELETE or MERGE, a query with a locking clause and a WITH list that changes
rows, if they call a function that writes; and row security policies that call
one. The classifier errs toward this. The changes stay private until COMMIT like
those of any other transaction, so other databases go on however long it is open.
Elsewhere *the serialized path* means this way or, where it isn't enough, the
installer.

### The installer

The store has one place for a writer, the installer, which all databases of the
cluster share. A commit takes it for as long as it puts its changes in place.
The rows, pages and index leaves of new files are made before that.

A transaction that changes at least 1,000 rows and an eighth of a table gives
the table a new file at COMMIT, and also each index whose entries change. That
holds for UPDATE, DELETE, MERGE, ON CONFLICT and the changes of foreign keys
and triggers alike. A row that it hasn't changed keeps its address, as other
transactions may have it locked or go by it. One that it has changed keeps it if
the page has room. If some don't, or if there are new rows, all indexes that the
changes name get new files. If a large UPDATE changes fewer rows of the table than that,
but at least 1,000 and one in 128 entries of an index, only that index gets a new file. What others commit to the table while the files are
made is put into them once the transaction has the installer. If it doesn't
fit, the transaction gives the installer back and makes the files again, twice
at most; the third time it keeps the installer meanwhile. Changes go in one by
one, under the installer, if the table has rows longer than a page takes (8 kB),
if the transaction also creates, truncates or rewrites the table or one of these
indexes, if the files need more memory than the write set leaves, or if
the transaction was prepared for two-phase commit.

These transactions hold the installer
from their first change to the end of the transaction, so that every commit
of the cluster waits for them:

- changes of what all databases share: CREATE, ALTER, DROP and GRANT of roles,
  databases and tablespaces, their comments, and ALTER SYSTEM;
- DDL in a SERIALIZABLE transaction;
- a transaction whose changes don't fit in the write-set allowance (see
  below), such as an UPDATE of all rows of a
  table too large for it;
- DDL in a DO or CALL outside a transaction block that contains COMMIT or ROLLBACK;
- any write while the server has no [snapshot](mvcc.md) of the database, neither an
  image in memory nor [one that reads the store](mvcc.md#snapshots-that-read-the-store);
- in a database whose snapshots read the store, also all DDL and TRUNCATE.

### Code that writes

DO, CALL, queries and the input of an INSERT, such as `SELECT transfer(1, 2,
50)` or `SELECT note(id) FROM t`, run privately if the code only changes rows. In READ
COMMITTED each statement of a VOLATILE routine sees the newest commits.
Every function that the text names counts, and what those name in turn, by
their words: one that mentions DDL, TRUNCATE, COPY, `lo_import` or the like,
also in a string or a comment, keeps the statement on the serialized path.
So does a COMMIT or ROLLBACK in DO or a procedure.

A query that calls a function for its rows reads what it began with to its end,
also in its sub-queries, and doesn't see what the function writes. The function sees
its own changes and, in READ COMMITTED, what others have committed by then.
What follows the query sees both. On the serialized path, and for temporary
tables, sub-queries of the query see the function's changes at once, which
PostgreSQL's don't.

Dynamic SQL and what the code calls while it changes or locks rows show only at
run time. If they need the serialized path, the statement is rolled
back and runs again there, so its work until then is done twice. Session-level
advisory locks return to what they were, and notices of the first run aren't
sent. Sequence values that it took are skipped.

### COPY FROM

The server reads all of the data before it writes the first row, so a slow
client holds no row lock and no key while it sends, and other writers go
on. As in an open transaction that has written, a statement that needs the
serialized path waits for the COPY, and later writers queue behind that
statement. The rows are then one statement on the newest snapshot: its
triggers, defaults, unique checks and foreign keys work and wait as for
INSERT. A COPY that the private path can't finish, for example one larger
than the private write set may be, is applied again on the serialized
path from the server's copy of the data, so that lock is held only while
the server works. It knows how many rows are to come, so after the first 1,000
it moves as soon as they show that the rest won't fit, not when the set is
full. Data over 8 MiB waits in a file in the data directory,
which has no name once it is open. COPY of a table that the statement
alone would send to the serialized path (an effectful default, say) holds
writer admission while the client sends, as before.

From 4 MiB on, threads read the values and make the rows while the client
still sends (`rattled/src/copy_early.rs`, `engine/src/early.rs`). They write
nothing and take no lock, and the server keeps the text, so a statement that
runs again has every row. What they made is used only if the table's columns
and the options are still the same when the rows go in; otherwise, and for
values that depend on the clock such as `now`, the rows are made from the
text then. At most 128 MB of one COPY's text and 256 MB of all are prepared
ahead.

On the serialized path the threads also lay the rows of a table into whole
pages with their log records, and into leaves of the image
(`store/src/slab.rs`, `store/src/noted.rs`), and sort the keys of its indexes
(`store/src/slab_pairs.rs`). The session only numbers the
pages and appends them, 128 at a time, with the pairs of each index. That needs 1,000 rows or more that
each fit on a page; others go in as before. A thread syncs the log behind
the load, so the session itself seldom waits for the disk. Other writers
wait while such a load is applied, but not while its client sends.

PostgreSQL writes each row as it arrives. rattleDB therefore reports a bad
row only after the client has sent all of the data, and a row that
conflicts with one that another transaction committed during the transfer
raises `23505` at its end.

A trigger function may write to any table. In READ COMMITTED each
statement of a VOLATILE one sees the newest commits, and a STABLE one
sees what the statement around it sees.

A referential action locks the rows that refer to the key before it
changes them. It waits for another transaction that changed one, then
leaves it alone if it no longer refers to the key. REPEATABLE READ
raises `40001` instead, also for a row that the snapshot doesn't see.

Some of these are only noticed while the statement runs. It is then
rolled back to its start, gives up the writer admission and row locks it
took, and runs again on the serialized path. A transaction that wrote
privately before keeps both, so two such transactions that each need the
serialized path cannot both go on: one gets `40P01`, without waiting for
`deadlock_timeout`.

An upsert follows PostgreSQL's speculative insertion. It takes the arbiters
one by one: it reserves the row's key there (waiting for an in-progress
inserter) and probes the latest committed state plus its own edits. If it
finds a conflicting row it drops the reservations and takes UPDATE on that
row, waiting for any holder. The keys of other unique indexes are only
reserved for a row that is inserted, so `ON CONFLICT (id)` doesn't wait for
who holds another key of a row whose `id` exists. If the row changed or vanished meanwhile it probes again, so
READ COMMITTED updates the newest version or inserts. REPEATABLE READ
raises `40001` ("could not serialize access due to concurrent update")
when the conflicting row is not the version its snapshot sees, for DO
NOTHING too. A row proposed twice raises `21000`.

A READ COMMITTED write set may use a quarter of `RATTLEDB_SNAPSHOT_BYTES`, or
three quarters of it if it gives a table a new file. An UPDATE of all rows takes
less than 400 bytes of that for a row of 50 bytes in a table with two indexes, one of
them on the changed column, and about 900 if it has to go row by row. An index takes 64 bytes for each row and twice its
keys; the first rows show how long those are, so one that has no room is
known before all rows are read.
All private sets share one pool of that budget, separate from the
published image's meter, so a large writer cannot disable the reader
image. The size counts COW leaves plus an estimate for the edit
journal and replay log. A statement that would exceed the allowance is
rolled back to its start and run again on the serialized path. Earlier
private edits and savepoints carry over, so the client sees no error.
REPEATABLE READ sets are charged to the pool but not capped, because
switching paths from a stale cut would raise `40001`. A switch must
wait for other private writers to finish; if one of them waits on a
row the switching transaction holds, the deadlock detector raises
`40P01` in one of them.

## Execution

* READ COMMITTED chooses candidates on a statement cut. After a
  conflicting commit the executor follows the logical row ID, discards
  deleted candidates and checks policies and predicates again. UPDATE
  evaluates assignments against the replacement and original FROM
  source. A locking query finds its rows as other queries do: relations
  listed with commas are joined on what WHERE asks of them, through an
  index, by equal values or, without either, pair by pair, and one whose
  condition only names a later relation waits for that relation. The executor retains each input TID, recomputes ON
  and USING with the updated lock targets and locks only sorted
  candidates that it returns, before counting OFFSET or LIMIT. Skipped
  rows do not count toward either.
* A transaction that already holds a row lock can request a stronger
  mode. The stronger grant is added beside the weaker one and waits for
  conflicting owners, so a NO KEY UPDATE followed by DELETE or a key
  change blocks a foreign key probe, as in PostgreSQL. A weaker request
  that the held mode covers returns immediately.
* REPEATABLE READ raises `40001` for conflicting updates, including
  changes that preserve the tuple bytes. A moved tuple keeps its ID.
  Delete followed by insertion never revives a deleted ID.
* A savepoint remembers the private change count and a position in the
  lock grant history. Rolling back removes later grants, including
  upgrades, and restores the earlier modes. A switch to serialized
  execution retains coarse admission through transaction end.

## When locks go

A commit that only wrote rows gives up its locks before its record is on disk.
Whoever takes one of them next sees the commit, and gets no final answer before
that is on disk too ([the rules](mvcc.md#locks-go-before-the-sync)).

| Lock | Goes |
|---|---|
| Rows, in all four strengths | early |
| Unique keys, and the keys of exclusion constraints | early |
| Tables, up to ROW EXCLUSIVE | early |
| The internal places among readers and writers | early |
| Advisory locks of the transaction | early |
| Tables from SHARE UPDATE EXCLUSIVE up, names of new objects | when the commit is published, and then so do all other locks of the transaction |
| Advisory locks of the session | not with the transaction |

The weak modes on tables don't tell their holder whom it follows: a statement
that takes ROW EXCLUSIVE after LOCK TABLE ... IN SHARE MODE has gone reads the
published state. So a transaction with a strong lock on a table keeps all it has
until everybody can see its rows. The other way round, whoever gets a strong
lock, or an advisory one, may count on the rows of those who had it before. Its
next statement in READ COMMITTED sees them, settled or not.

In a database that works [one at a time](mvcc.md#one-at-a-time) only the
place among the writers goes early, and with it the store. Its rows have no locks
there, and all other locks stay until the commit is on disk.

## Prepared transactions

A [prepared transaction](mvcc.md#two-phase-commit) has no session. PREPARE
hands its locks to a stand-in owner, a number from 3000000000 up that no
backend process ID can equal, so ending the session leaves them. They are
waited for like any others, with `lock_timeout`, cancellation and
deadlock detection, and `pg_locks` shows them with a null `pid`. Because
row IDs are process-local, the record names a locked row by relation and
TID, and the manager follows the row on each published image. A KEY SHARE
row lock, which lets others move the row, is also kept by a unique key of
the row. Session-level advisory locks stay with the session.

## Waiting and observability

The weak table modes, up to ROW EXCLUSIVE, don't conflict with each other. A
session notes them in a list of its own, so that statements on many
connections don't share a mutex (`crates/store/src/locks/light.rs`). Whoever
wants SHARE or more on a table first turns this off for it and moves the locks
that others have to the common lock table, where it then waits as usual.

Locks on rows and unique keys that only one transaction has or wants aren't in
the common table either, but in one of 64 smaller ones
(`crates/store/src/locks/single.rs`). The second transaction that wants such a
lock moves it to the common table, and it stays there until nobody has it.

A [large DELETE](dml.md#many-rows) takes one lock for all its rows and one for all their
unique keys (`crates/store/src/locks/spans.rs`). Such a span knows the rows by a sorted list
and the keys by the image from before the DELETE. As long as there is one, whoever wants
a row or key looks into the spans first, and moves a lock that one of them has to the
common table. A span has
the rows up to the first that somebody else has, in the order of their addresses. Then the
DELETE waits for that one, and takes a span of those behind it, so whoever has the row can
still get later ones, as in PostgreSQL. After 20 such waits it takes the rest one by one.
For keys there is no span at all while somebody else has one of them.

An [INSERT of many rows](dml.md#many-rows) has one such lock for all the new keys of the
table's unique indexes. Those who insert one of the keys wait for it as for any other. Two INSERTs that
have no key in common go on side by side. If a key of the span is somebody else's, the
INSERT takes its locks one by one, in the order of its rows, up to that one. PREPARE TRANSACTION turns spans into single locks.

There, one mutex protects the queues and wait graph. Each waiting session
has one outstanding request. Incompatible predecessors block a new
request except when a conversion already blocks that predecessor.
Each queued request has a condition variable. Releasing a lock
wakes eligible waiters on that resource. Timed waits release the mutex. Cancellation and
socket checks run outside it. A waiter sleeps until it gets the lock, its
session is cancelled or terminated, or one of its time limits is over. Every
100 ms it looks whether its client is still there, and once it has waited for
deadlock_timeout it looks for a deadlock every 10 ms, since others can close
a cycle later. NOWAIT and lock_timeout raise `55P03`.
Cancellation and statement_timeout raise `57014`. transaction_timeout ends the
session with `25P04`. Zero disables
lock_timeout. Negative timeouts and a zero deadlock_timeout raise
`22023` as in PostgreSQL. The commit-time wait for the installer also
honours cancellation and disconnect. After deadlock_timeout (default one second), a waiter
walks current blocker edges under the mutex. If a cycle returns to the
waiter and exists only because of the order of a lock's line, the waiter
behind passes the one ahead, as PostgreSQL reorders its queue. Any other
cycle raises `40P01` and removes that request before waking peers.

pg_locks follows PostgreSQL's shape. Each transaction with an ID holds
`transactionid` ExclusiveLock on it. Row locks live in tuples, so
holders show no tuple row. The first waiter for a row holds the `tuple`
lock (AccessShare, RowShare, Exclusive or AccessExclusive for the four
strengths) and waits with ShareLock on a holder's `transactionid`; later
waiters wait on the `tuple` lock. A unique-key waiter waits on the
inserter's `transactionid`. `pg_blocking_pids(pid)` follows the same picture: the
first waiter for a row is blocked by its holders, a later one by the waiters
ahead of it, and a prepared transaction counts as 0. Relation grants and requests are listed
with their modes; internal schema and writer admission are omitted.
Tuple page holds the logical slot. Active `SERIALIZABLE` predicate
locks appear with `mode = 'SIReadLock'` and `granted = true`.
pg_stat_activity reports the same
waits as wait_event_type `Lock` with wait_event `transactionid`, `tuple`
or `relation`. A transaction gets its ID at its first write, row lock,
key reservation or txid_current(), as in PostgreSQL, and reports it as
backend_xid from then on. Monitoring queries on pg_stat_activity
and pg_cancel_backend/pg_terminate_backend skip the schema lock, so an
operator can stop a session that queued DDL is waiting behind.

## Limits

Locking SELECT materializes the joined candidates before locking.
Memory is charged for the joined rows. Locks reach through outer
joins, parenthesized joins, subqueries in FROM and views, and a
conflicting commit makes the whole join run again on the new row. WITH
TIES in a locking query raises `0A000`, which PostgreSQL accepts with a
plain lock and refuses with SKIP LOCKED. A read-only transaction
cannot lock rows (`25006`). Some key assignments take a stronger
mode than needed. Serialized statements (listed above) exclude every
private writer for the rest of their transaction. A READ COMMITTED
refresh after a concurrent commit puts that commit's changes into the
image of a transaction with 32 edits or more. A long upsert, which looks at
the newest commit for each row, therefore takes little longer beside many small
ones. All private edits are staged again on the new image only if others changed
more entries than the transaction did, or an index entry or row that it changed
too. Unique and foreign key checks against a
newer root reuse one overlay per root and stage only new edits. A switch
from a stale RR cut to the physical transaction can raise `40001`
on unrelated changes. The classifier remains conservative around
effectful definitions. The lock table belongs to
the process; only weak table locks stay out of its one mutex.

Run `tests/isolation/run.py` against a disposable cluster, followed by
`tests/isolation/admission.py` on rattleDB. The latter also drains 1,000
jobs with eight clients. `tests/isolation/alterations.py PORT` migrates
tables that others write and read, and checks that nothing gets lost.
`tests/isolation/serializable.py PORT` looks for anomalies among random
SERIALIZABLE transactions. The crash harness's `writers` mode kills a
server with queued updates and checks the recovered state twice.
