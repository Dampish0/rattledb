# Concurrent transactions (MVCC)

A primary can answer a SELECT while another connection has an open
write transaction. The answer contains all edits through one committed
decision. The next decision is invisible in its entirety, including
changes to indexes and definitions.

## What clients can rely on

* READ COMMITTED chooses a fresh committed image at statement execution.
  READ UNCOMMITTED has the same visibility.
* REPEATABLE READ keeps the first query cut through transaction end.
  BEGIN alone does not choose that cut. A writer still sees its own
  preceding commands. Updating or locking a version replaced since
  the cut raises `40001`, even if the new row has identical values.
  Changes to unrelated rows do not invalidate private writes.
  Upgrades to the serialized path still validate the whole cut.
  The cut retains its original definitions. DDL run from a routine or
  trigger, which does not pass the
  top-level barrier, cannot change the columns or tables an open RR
  reader sees. A commit that changed nothing leaves the CSN alone, so it
  does not invalidate RR cuts.
* SERIALIZABLE runs on snapshots and private write sets with
  [Serializable Snapshot Isolation](#serializable-snapshot-isolation)
  (Cahill/Ports/Fekete predicate locking): disjoint transactions execute
  concurrently, and dangerous rw-antidependency structures raise `40001`
  ("could not serialize access due to read/write dependencies among
  transactions"). When snapshots are disabled or a statement falls back to
  the [installer](locks.md#the-installer), the transaction takes its lease and
  still checks concurrent SERIALIZABLE readers at commit.
* In an explicit transaction, a portal materializes once and retains a guard
  while there are unread rows. Resume returns
  the remaining values from that execution, including after an RC refresh
  or publication of a new root. Sync retains explicit portals. Transaction
  end and disconnect discard them.
* Plain INSERT, UPDATE and DELETE, upserts, sequence calls and serial
  defaults, locking SELECT and LOCK TABLE use private write sets.
  Disjoint writers can execute statements and remain open together.
  So do the triggers and referential actions of those statements, DO, CALL
  and functions called without FROM that only change rows.
  So does DDL that makes [new objects](locks.md#new-objects) or [changes a
  table](locks.md#changing-a-table), and work on [temporary
  objects](locks.md#temporary-objects). Other DDL keeps its changes in a private
  write set too, but [has its database to itself](locks.md#alone-in-the-database).
  Few statements take the installer for the rest of the transaction. See
  [locking](locks.md#what-runs-privately) for the exact list,
  the write-set allowance, waits and SQL support.
* The protocol uses SQL lexer tokens for BEGIN and START options because
  the AST keeps the access mode but discards the isolation clause.
  Standalone SET TRANSACTION ISOLATION LEVEL and the pg_dump RR read-only
  form use the same settings. The grammar itself is unchanged.

## Advisory locks

`pg_advisory_lock`, `pg_try_advisory_lock` and `pg_advisory_unlock`, their
`_shared` and `_xact` forms and `pg_advisory_unlock_all` take one bigint or
two int keys and follow PostgreSQL 17. Session locks are counted, survive
COMMIT and ROLLBACK and last until unlocked, `DISCARD ALL` or the end of the
session. Transaction locks end with the transaction or with ROLLBACK TO. One
session's holds never conflict with each other.

They are kept in the same lock manager as row and table locks, so
`lock_timeout`, `statement_timeout`, cancel and deadlock detection (40P01)
cover them, also across kinds. `pg_locks` shows them as `advisory` with
`classid`, `objid` and `objsubid` (1 for a bigint key, 2 for two ints). A
session may hold 100,000 in each scope; more gives 53200.

Waiting holds no engine lock and not the single-writer reservation, so other
sessions go on writing and unlocking. A `SELECT` of nothing but these
functions on constants, parameters or their `hashtext` also skips the schema lock, so that the
holder's DDL doesn't wait for the waiter. Some waiters do hold more than in
PostgreSQL, because of how they run:

- a waiter in any other statement holds the schema lock in access mode, so
  DDL by the holder gets 40P01 or makes a waiter get it;
- a waiter in `DO` or `CALL`, or in a transaction that has run DDL, holds the
  writer reservation, so a holder that then writes and can't proceed beside
  it ends in 40P01.

## Session and admission

The protocol session owns prepared statements, portals, settings, timer
and cancel state. Its batch owns a private engine, including identity,
temporary objects, notices, the procedural plan cache, transaction clock
and savepoints. A schema generation change replaces definitions and
invalidates cached plans. A transaction with new objects of its own keeps
them among the newer ones. Parse and Describe can use committed definitions
before installer admission. Privileges are rechecked at execution. During
standby replay Parse and Describe keep the previous definitions. Only a
failed reload fences the server.

Logical schema and writer locks cover admission to private and
serialized execution. A DDL request waits before taking physical
ownership, allowing earlier writers to commit. An engine that must
switch execution paths replays its private changes under exclusive
writer admission. The switch translates savepoint marks as it goes.
There are three ways to run a statement that writes, and a session tries them
in this order: private, private and [alone in the
database](locks.md#alone-in-the-database), and with the installer's lease from
its first change on.

The server gate issues checked tickets under a short mutex. Each
queued ticket has one condition variable, and tickets are served in
order. A session that finds the lease free takes it even if others wait,
because waking one of them takes longer than most commits; after 16 such
turns the head of the queue goes first. A timed wait checks cancellation, statement timeout and socket EOF
outside the gate mutex. Removing a waiter passes a pending wakeup to
the new head. The session owns the lease through rollback or local
publication, except in a [group commit](#group-commit). A failed connection
drops the batch and undoes its writes. The installer releases the gate
before synchronous replication waits.
Backup boundaries, standby replay and promotion use the same gate.

## Two-phase commit

`PREPARE TRANSACTION 'gid'` does everything COMMIT does up to the
install: deferred constraints and triggers fire, a private write set is
validated, and a serializable transaction passes its SSI checks. It then
writes one durable record (see [the catalog](catalog.md)) in a small
store transaction of its own: the gid, owner, database, time,
transaction ID, the logical log of the write set and the locks held. The
session is outside the transaction afterwards. `COMMIT PREPARED` replays
the log into a store transaction, deletes the record in that same
transaction and publishes it as an ordinary commit, so a crash, a standby
or a restored backup sees either the record or its effects.
`ROLLBACK PREPARED` deletes the record. The locks are released after
either. Both need the owner or a superuser, connected to the database of
the record. A standby shows records and cannot finish them.

Nothing of a prepared transaction is in the heap, so no other transaction
sees it, and the rows its log names by TID stay where they are because it
holds their row locks. The records are read and their locks taken before
the server accepts connections, and again when a standby is promoted.

A transaction on the private path keeps its log as it is. One that went
to the serialized path (a very large write) has its physical changes undone
at PREPARE and keeps the same logical log, built from its command journal.
It holds exclusive writer admission until it is finished, so every other
writer of the database waits. It also gets a new transaction ID at COMMIT
PREPARED: the rows' `xmin` differs from `pg_prepared_xacts.transaction`.

A transaction cannot be prepared (`0A000`, and it rolls back) if it changed
definitions, or made, removed or extended a large object by a page, or if it
ran an UPDATE on the serialized path. The command journal doesn't name the
index entries that an update kept because its row stayed in place, and a
replay may have to move that row.

Serializable predicate locks are kept in memory. After a restart a
prepared serializable transaction keeps its row and table locks, but new
serializable transactions no longer check conflicts against its reads.

## Snapshot bridge

There is no durable format change. A quiescent startup scan gives each
live row a process-local (relation OID, generation, slot) identity.
The generation names a complete bootstrap. Row slots increase monotonically
within it. A moving update transfers its identity to the new TID, while
a delete followed by an insert at the same TID creates a distinct ID.
The old TID and old index memberships still exist in every older root
that contains them. Row IDs are meaningless across restarts or rebuilds.

The physical installer appends logical heap and index changes to a command
journal alongside the existing undo chain. A savepoint carries independent
journal and physical marks. Rollback truncates the journal. Statement
execution freezes candidate input where a callable can modify it.
Each private writer lazily forks the committed heap and index directory.
Its COW pages hold the transaction's own changes. Inserts take local
TIDs with a slot outside the physical page range. Updates keep their
local TID. An RC refresh applies the transaction's ordered edits to
the new root. A rollback to a savepoint truncates the edits and
reconstructs the surviving overlay. A set of up to 32 changed rows and index
keys waits (`crates/store/src/late.rs`): the transaction reads the committed
root itself, and the overlay is made once a statement reads a table that the
set changes. A short `SELECT` or `UPDATE` of one row by a unique key doesn't
need it either while all changes of that table kept their rows' keys and
places (`Txn::seen_by_key`): the root says where the row is, and the last change what it
holds. So a short transaction that changes a row here and a row there
never makes one, though others commit between its statements. One edit of many
rows, as a large INSERT or an UPDATE of an indexed column makes it, may wait as
well until the next edit or statement, as long as its overlay would certainly
fit into the memory for the set: such a statement mostly commits at once, and
the overlay would copy a leaf for nearly every index entry. Definitions, new
relations and other larger sets are staged at once. When a refresh finds at least 32 edits,
the changes that others made since are added to the overlay instead, unless
they touch a relation that the transaction changed too. The same holds for
the view that unique keys are checked against. A new index is one edit with all its
sorted keys, and commit writes it in bulk. Commit translates every temporary
TID and subsequent move as it applies the row values and index keys
to a single store transaction. SQL expressions do not run again.
An UPDATE that keeps the key of an index leaves its entry alone; the edit
names the key, and commit moves the entry only if the row has to go to
another place. Two keys are the same only if their stored bytes are, so not
`1.0` and `1.00`. General exclusion constraints always check the new row.
PREPARE TRANSACTION writes such an edit as the entry's removal and addition,
as before, so its record keeps its format.

Within a transaction, a repeated `UPDATE` or `SELECT` of one row by a unique
key goes a shorter way (`crates/engine/src/step.rs`), whether it is prepared or
sent again with other constants. The update locks the row that the key leads
to, waiting for it if need be, tests the conditions again if others have
changed the row, and writes the new version, without a plan's usual steps. It
leaves a value that doesn't fit or a check that fails to the usual way, before
it has written anything. A table with triggers, foreign keys on either side, policies,
generated columns, partitions, children or columns of a domain never takes it,
nor does an update that changes an indexed column, has `RETURNING` or `FROM`,
or calls a function.

So does a repeated `INSERT` of one row of `VALUES`, in a transaction or alone.
It computes the row, defaults, sequence numbers and identity columns included,
and takes the locks, tests the constraints and looks up the keys as usual and
in the usual order, with the same errors. It doesn't go this way with
`ON CONFLICT`, a sub-query or a function that isn't built in, nor into a view,
a partitioned or temporary table, or one with triggers, rules, foreign keys,
policies, generated columns, columns of a domain or composite type, or an index
on a condition, on an expression or with a deferrable constraint.

Uncommitted private changes have no WAL or recovery state.
At least 32 new rows of one statement and table in a row (COPY, INSERT with
many rows or a SELECT) are installed as a run (`store/src/run.rs`): the rows
page by page, then the pairs of each index in key order, up to 16,384 under
one hold of the state lock. Each page is logged once. Up to 512 new pages of
a table or of a new index are made and logged at a time. The thread that
commits and up to `max_parallel_workers_per_gather` others fill them and encode
their log records, checksums included; the records are appended by the one
thread, in the order that they would have without help.

A `COPY` on the serialized path of at least 1,000 rows at a time brings its
pairs with it (`store/src/slab_pairs.rs`): the threads that lay the rows into
pages also sort the keys of each index, and make the undo records and the
leaves of the image. The session fills in the numbers of the pages, logs the
undo and adds the pairs, behind all others with `Btree::extend` if their keys
are larger, else as a run. It first asks whether a unique key is there twice or
already, and if so writes the rows one by one, which finds the error. Such an
undo record keeps no values of its keys; a transaction that is prepared for a
two-phase commit reads them from its rows.

An index that has no pairs yet and gets at least 1,000 in another way is built
from its leaves up instead. First the undo records of all pairs are logged, then the new
leaves, the levels above them, and last the metapage. Until then nothing refers
to the new blocks, so a crash before it leaves an empty index, and undoing
pairs that aren't there changes nothing.

The new image takes
their additions together too, so it copies a leaf once, not once per row.
The private overlay takes them together as well (`store/src/many.rs`). COPY and
INSERT with a SELECT, where no trigger or function could notice, gather their
rows, check and reserve the unique keys of all of them, then add the rows and
the pairs of each index at once (`engine/src/trigger/gather.rs`). A load that
has to wait for another transaction's key first takes the free keys before it
and checks their rows, in order, as if it had added them one by one. So it
never waits with the key of an old row, which its deleter would need. A
statement on the serialized path gathers its rows in the same way and writes
them as an installed run.

A relation's entries are in sorted copy-on-write leaves of up to 128
entries, and its leaves in twigs of up to 128 leaves (`store/src/leaves.rs`).
A candidate root copies the leaves and twigs that it changes and shares the
rest, so a commit costs about the same in a small and in a large table. It also
costs about the same in a database with many tables: what an image has of each
relation is in a directory (`store/src/shelf.rs`) of about as many parts as the
square root of their number, of which a candidate copies those that it changes,
and it notes which relations these are, so only their pages are charged and
their files measured. After a change of definitions it looks at all of them. Heap
leaves map TIDs to IDs and encoded rows. An entry holds only the part of the ID
that differs from row to row, since all rows of a relation in an image have the
rest in common.

Even the copy of a leaf or of a list is put off. Everything in it counts its
references, and with many sessions on many processors that counting is what
costs. So a changed leaf shares the entries of the old one and notes up to 16
changes beside them. Once a leaf has 8 of them and nobody else holds its
entries, the next one who changes it puts them in their places in the old
leaf's own vector first, and packs the bytes of the rows into the buffers that
they were in. So a leaf that is changed again and again stays where it is in
memory. Otherwise all entries are copied at the 16th change. A longer list of leaves or twigs is shared as a whole too,
with up to 32 replaced parts beside it. Whoever needs all entries of a leaf in
order, such as a scan, puts the notes in their places first. A look by address
or key doesn't. What such a list keeps in memory of the leaves that were
replaced stays charged, and is limited to an eighth of its own parts and to as
many changes as it has parts.

Index leaves order encoded keys and TIDs using the physical tree's key
codec and prefix rules. New tables enter by full scan. An index that was built
from sorted keys enters with those keys: the image, the private overlay and the
build share them in parts of 64, so they are in memory once and nobody reads
the new pages. If the same transaction drops the index again, the image lets
go of it.
Drops retire the entire relation. A change batch carries the transaction
ID, decision CSN, exclusive WAL end, catalog version and the number of
edits. Even an empty decision has a watermark. A reset requires a complete
image. The edits themselves are freed once they are in the image: those of a
load would take more memory than its rows. There is no change feed or replay
cursor.

The engine prepares these changes before commit. The installer forces
the WAL through the existing replication publication path, seals the
candidate with the exclusive end and swaps the complete root and schema
under the publication mutex. An uncertain force or failed publication
fences access until recovery. Rollback and disconnect never publish a
transaction image. Sequence counters live outside images in the
store's cluster-wide allocator ([sequences](dml.md#durability-and-replication)),
so values taken by aborted transactions are never reissued. A newly
created sequence stays private until commit.

## Group commit

A commit that only wrote rows doesn't hold the lease while its WAL record is
forced to disk (`rattled/src/settle.rs`). Under the lease it installs its
rows, logs its decision and puts its sealed root in a queue. Then it gives
the lease back, so the next commit can be installed on top of it, and one
sync covers all that have been logged by then. What needs no order happens
outside the lease: the pages of the changed rows are loaded before it, with the
log records of those that must be [logged whole](storage.md#pages-before-the-gate),
the transaction's private copies are freed after it, and an insert into a large table
leaves it to a thread to [look for room](storage.md#free-space) in old pages. After the sync the queued
roots are published in the order of the log.

Until then readers don't see the commit: they get the last published root, and
its transaction ID counts as running. Only its locks go before the sync, see
[below](#locks-go-before-the-sync). No session gets a final answer that a crash
could take back. A serializable transaction gets its commit number under the
lease and counts as unfinished until its root is published.

A session that finds the lease free takes it and commits alone. While one
holds it, those of a database that also want to
commit a few changed rows (up to 256 row and index entries) put their
transactions in a line (`rattled/src/group.rs`). The first in line waits at the
gate for all of them. Then it installs up to 32 one after the other, each with
a decision of its own in the log, and makes one image that shows them all. That
costs the lease one handover for the group instead of one for each commit, and
the lists of leaves that several commits change are copied once. The next group
forms meanwhile. Each transaction still fails or commits alone: a serialization
failure of one, or definitions that changed under it, are answered to its
session and leave the others as they are. A session that waits in the line can
be cancelled until somebody begins to install its transaction. Larger
transactions, those with definitions of their own, and all commits while the
database has no image, or little memory left for the next one, take the lease
themselves.

The log can have several syncs at work at the same time, on disks where that
pays ([WAL](wal.md#durability)). So a commit that comes during a sync need not
wait for its end first. Commits are published in the order of the log anyway.

Every other holder of the lease first waits for the queue to empty: changes
of definitions, VACUUM, ANALYZE, a transaction on the serialized path,
PREPARE and COMMIT PREPARED, notifications, backups, promotion. If the sync
fails, nobody knows which of the queued commits survive, so the server stops
serving until it has been restarted and has recovered.

### Locks go before the sync

A commit is *unsettled* from the moment it is installed until its record is on
disk and its root is published. Its locks go at the start of that time, so
that sessions that change the same row wait for each other's work but not for
each other's syncs. One sync then covers many changes of one row. These rules
keep that invisible:

1. **What a transaction has seen is on disk before it ends.** Whoever takes a
   lock may read a state that isn't settled: the row that it waited for, the
   key that is there already, the parent of a foreign key. The transaction
   remembers the newest such state, its *floor* (`locks::Floor`). Before the
   client gets the answer that ends the transaction, the log is on disk up to
   the floor's end, and not just to the end of the commit that was waited for.
   So it is for COMMIT, with changes or without, for a statement by itself,
   also if it changed nothing (`UPDATE 0`, `DO NOTHING`, `SKIP LOCKED`), for
   PREPARE TRANSACTION, for ROLLBACK, and for an error that ends the
   transaction, such as a duplicate key. A NOTIFY goes out after that wait. A
   failed COMMIT waits for all that is installed, as a serialization failure
   can come from commits that left no other trace.
2. **Only who takes a lock sees such a state.** Every other statement reads the
   published root. Roots are published in the order of the log.
3. **A transaction never goes back.** In READ COMMITTED each statement reads the
   newer of the published root and the floor. Statements of an open
   transaction may show the client rows that aren't settled, and so may an
   error after which a savepoint lets the transaction go on. They are no more
   final than the transaction itself.
4. **A kept snapshot is a published one.** REPEATABLE READ and SERIALIZABLE
   never start on a floor, and SET TRANSACTION SNAPSHOT waits until the snapshot
   that it takes over is settled. Changing a row that an unsettled commit
   replaced raises `40001`, after the wait of rule 1. For the conflict checks of
   serializable transactions a commit still ends when it is published.
5. **If the sync fails, nobody is told of success.** All databases go offline as
   before, and whoever waits for a floor gets the error of the log.
6. **New states come before free locks.** The root that shows a commit is what
   the next holder of a lock reads (`locks::Manager::publish`) before the first
   lock of the commit goes. Without such a root nothing goes early.

This holds for commits that only wrote rows, in groups or alone. All others,
which drain the queue first, keep their locks until they are published: changes
of definitions, VACUUM and ANALYZE, two-phase commits, commits with
notifications, those on the serialized path, and all on a standby.
[Transaction locks](locks.md#when-locks-go) says which locks go. A database that
works [one at a time](#commits-without-an-image) has its own way.

To all others the transaction ID of an unsettled commit is in progress, in
`pg_current_snapshot()` as in `pg_xact_status()`. To a transaction whose snapshot
shows the commit, it is finished.

## Transaction IDs

A transaction gets its ID at its first write: its first private edit,
row lock or unique-key reservation, or txid_current() and
pg_current_xact_id(). The store's single ID counter issues it, and the
write set installs under that same ID at commit, so WAL, checkpoints,
replication and `xid=` recovery targets see the ID the client saw.
backend_xid reports it from then on. The `_if_assigned` forms never
assign. Readers and transactions that never wrote have none. IDs are
issued in first-write order but decided in commit order; the installation
of rows stays serial, so the WAL still holds one transaction's records at a
time and PITR stops exactly at the target's decision
([backup](backup.md)). An ID that wrote nothing durable can be issued
again after a crash, as in PostgreSQL. A transaction falling back to
serialized execution keeps its ID. Deviations: an ID that only locked
rows or was only read back logs no decision, so it is no `xid=` target
([backup](backup.md)); a standby raises `XX000` "cannot assign
TransactionIds during recovery"; backend_xmin
is not available. See [system columns](query.md#system-columns) for xmin.

pg_current_snapshot() tells which transactions count as finished
(`store/src/running.rs`). The cluster keeps the next ID and the set of IDs in
progress under a lock of their own, so nobody waits for the installer to get
an ID. One enters when it is drawn and leaves when its session has published or dropped
its work, and the installer's when its commit is published. Each image also carries
that set as it was when the image was published. A transaction reading the
newest image takes the set as it is now; one reading an older image takes that
image's. So an ID that counts as finished is never missing from the rows the
same snapshot reads, which is what outbox readers rely on. The reverse can
happen for a moment: a row whose transaction still counts as running.
pg_xact_status() answers from the same set and a list of the last 65,536
rollbacks. Neither is stored: after a start or a promotion the outcome of
older transactions is NULL. A standby refuses pg_current_snapshot() (0A000),
as the primary doesn't send its set.

`COPY ... TO` reads its snapshot like a query, so `pg_dump` works beside
writers and doesn't hold them up. Only if its own query writes, or calls code
that may, does it run alone under the installer lease.

`pg_export_snapshot()` puts the image that the statement reads, and the
definitions that go with it, on a list for the whole cluster
(`engine/src/exports.rs`) until the transaction ends. `SET TRANSACTION
SNAPSHOT` takes both over (`rattled/src/importing.rs`), so parallel `pg_dump
-j` works. The importer counts as a reader of its own and shares the
exporter's lock on the definitions without queueing, so a waiting `ALTER
TABLE` can't get in between and stop both. Unlike PostgreSQL, it also sees the
definitions as they were at the export, and a transaction that has changed
definitions can't export (0A000). The lists of exported snapshots are in
memory only.

A reader takes an Arc guard under that same mutex, once per statement. All
row accesses then borrow its session-local transaction, including index
fetches, subqueries, joins, nested SQL and policy evaluation. Reader
transactions have no live store owner. The installer route handles
effectful calls. Foreign key checks can run against committed
and private rows. The conservative classifier considers overloads, nested
routine bodies, defaults, views, domain checks and defaults, and
policies. It can serialize unrelated queries when an effectful
definition is present. Existing row-local RLS restrictions remain in
force. A user aggregate counts as its support functions do. A user operator
or cast runs its function without naming it, so one with an effectful
function makes every statement count as effectful. Each
schema generation publishes a plain-data effect summary beside the
definitions. Sessions classify outside the publication mutex and cache
results per generation and text. They check that the generation did not
change before using the result. Text that is empty, unlexable, or not
aligned with the parsed statements (a `BEGIN ATOMIC` body in a
multi-statement query) is unsafe. A word such as `comment` or `call`,
which acts only where a statement begins, counts in routine bodies but
not in a query, where it is a name.

The classifier is not trusted to be complete. Any write that a snapshot
reader reaches sets a sticky flag on its transaction. That statement's
outcome is void even if a plpgsql `EXCEPTION WHEN others` handler caught
the error. Results are materialized before they are sent, so the
session discards the first run and reruns the statement once under the
installer lease.

RC adopts the latest installed state at the next statement. RR validates
the CSN before switching to serialized execution. A stale RR snapshot
never reads the live heap.

## Images on a standby

A standby repeats whole WAL prefixes under the lease, and its images follow
them, so its readers need no lease either. `Restart` notes for each relation
what a range changed (`store/src/touched.rs`): of a heap the numbers of the
pages, of an index the entries that the undo records name. Then
`First::repeat` (`store/src/follow.rs`) compares the rows of those pages with the
image's, and looks up the entries. What differs becomes edits of the next
image, which gets one CSN however many commits the range had. Past 64 MiB of
notes a relation is read again as a whole. A new or replaced file is, too.

Definitions are read again after a range that changed the catalog; the schema
generation then changes. Promotion does that as well and keeps the images, and
transactions that began before it stay read-only to their end.
`rattled/src/following.rs` decides when: after each range, but while the standby
is behind at most once a second and for a fifth of the time. Who takes the
lease in between has the images follow first, as the store itself is ahead of
them. A database without an image takes the serialized path.

## The first image

The server listens as soon as the definitions of all databases are read. A
database whose relations take up to 32 MB gets its image before that, and so
does one with prepared transactions. The image of a larger one is made in the
background, one database after the other. Until it is there, single statements
take the way of a database without an image: one after the other, under the
installer lease. An UPDATE, DELETE, MERGE or `INSERT ... SELECT ... ON CONFLICT`
over a large table waits for the image instead (`Batch::patience`). Row by row
it would hold up every other write: an UPDATE of 2,000,000 rows for 25 s,
where it takes 1.4 to 8 s with the image, and a DELETE of 1,800,000 for 9 s. That
DELETE alone is faster without the image, for with it it takes 12 s, but the
other sessions go on. A statement waits for 1 ms for each page of the table at most, and
not at all if its condition asks for single rows: a key that no more than
1,000 rows have, a list of unique keys, or a cursor's row. In a join, the smaller
side counts. The first statement of a block that needs rows waits for the
image, up to a minute. So does a change of definitions
that is private once there is an image, such as `CREATE TABLE` or `TRUNCATE`:
without one it locks all definitions, and if an open block has read by then,
everyone would wait behind it for that block. A database that `CREATE DATABASE`
copied from a large one gets its image in the same way, and so do all large
ones after a promotion that have none. On a standby it waits until all log of the
primary is there, but at most 10 seconds.

The background thread copies pages in runs of 1 MB, for at most 5 ms or 4 MB
at a time, under the installer lease, and gives way to commits in between. If
it had to wait more than 40 ms for the lease, because statements take long, it
goes on for as long as it waited, up to 1 GB or a quarter of the budget. Up
to eight threads check the pages and build leaves from them, without the
lease. What is committed from the first copy on is kept as a list of changed
rows and index entries. The image takes them in, in the order of the commits,
after all pages are read, and for the last time under the lease under which it
is published. Each entry of the list says what an address or an index key
holds after the commit, so it doesn't matter whether the copy of that page
shows it already. Three things make the thread read again:

- A relation that was created, emptied, filled or replaced meanwhile is read
  again as a whole.
- If a commit can't list its changes, or the lists take more than a quarter of
  the budget, the image begins anew. The fourth time it keeps the lease until
  it is done.
- If the budget and the scratch file have no room, the database goes on
  without an image, and commits retry as described below.

A stop doesn't wait for an image.

## Budget and reclamation

`RATTLEDB_SNAPSHOT_BYTES` defaults to an eighth of the machine's memory,
or of the container's limit if that is lower, and to 256 MB at least. Zero
selects serialized operation.

A database that outgrows the budget keeps its snapshots. Leaves that nobody
has read lately go to a scratch file in the data directory and are read back
when they are needed, so its reads are slower but still wait for nobody. The
file is bounded by `RATTLEDB_SNAPSHOT_SCRATCH_BYTES`, by default four times
the budget; zero turns it off. It has no name while it is open: it ends with
the process, is in no backup, and nothing in it is needed after a crash. Each
leaf in it has a CRC-32C. One that can't be read back fails the statement with
`58030` or `XX001`, and the next commit builds the image from the store again.
Published leaves never change, so each is written at most once. Changes
of open transactions always stay in memory.

Packed columns, which reports read instead of rows, may keep an eighth of the
budget when memory is short, and don't go with the rows. The rest of them goes
to a second scratch file of the same kind, which takes at most an eighth of
what the first one may take, in addition to it
([packed arrays](columns.md#when-memory-is-short)). One that is damaged, or for
which there is no room, is made again from the rows.

The file isn't larger by default because it takes room from the tables. On a
full disk an image that finds no room is given up and commits go on, but the
file keeps what it has: the tables and the log then run out of space that much
sooner, and a server that can't write those has to be restarted. So raise the
limit only by what the disk can spare.

A database that doesn't fit the budget and the file together goes on [without
an image](#without-an-image).

The cap charges what the leaves take in memory and each root's own maps.
A leaf keeps the bytes of its rows of up to 1 KiB one after the other in
buffers of up to 8 KiB, and index keys of up to 22 bytes in its list of
entries. Longer ones have an allocation each. So have changed rows until 8 to 16
changes have come together in their leaf, or more if packing it again
would save less than a sixteenth, or an eighth where that takes a copy. When a leaf is built, packed or read back, the
sizes of its vectors and buffers are added up, as the allocator rounds them,
and each change adjusts the sum. Columns kept for queries are charged to their
leaf, too. An eighth is added to the sum, because the allocator's own pages are
never quite full. So a short row is charged 60 to 80 bytes beside its values,
and an entry in an index with a short key about 45. Private SQL values, replay logs and lock tables
are outside this estimate. Private write sets have their own pool and
per-transaction allowance (see [locking](locks.md#what-runs-privately));
exceeding it moves the transaction to the serialized path rather than
failing. Each leaf and twig charges a shared meter once while any root
references it, and each root charges its own maps. A new root
that shares most leaves with a pinned old one costs only the changed
ones. For tables of 1,000,000 to 4,000,000 rows the resident memory was between 8 %
below and 17 % above the charge after a start, and after 100,000 to 200,000
updates.
The buffer pool comes on top of that. A bulk load or a new index can leave up to
some 150 MB of freed memory, which the allocator uses again but cannot give back,
because live leaves lie in the same segments. A dropped table leaves more of it.
Candidate construction and temporary SQL memory are separate. If coverage exceeds the budget and the
scratch file, the new decision disables the snapshot route. Previously pinned readers keep
their images. Any other failure to build an image also disables the
route; the server is not fenced.

If publication loses image coverage, a private writer's next statement
reruns on the serialized path. At commit, the writer installs its edits
physically; deferred checks then run against the physical heap under
exclusive writer admission. Only REPEATABLE READ raises `40001`, when
its cut is stale.
A disabled route retries a complete image after a backoff of 1, 2, 4,
and up to 1024 decisions. Without a scratch file it retries only once the
last image size, or the whole budget after a failed complete build, fits
beside the roots still pinned. A schema change, VACUUM, promotion or restart retries
immediately.

Set `RATTLEDB_SNAPSHOT_CHECK=1` to compare each candidate against the entire
physical heap and ordered index streams before committing, apart from
sequences, which are never read from an image. It is intended for tests and
does not evaluate SQL twice.

The last Arc release reclaims an obsolete directory and its unshared
leaves immediately. No background scan is required. VACUUM runs through
the installer and advances an empty decision, forcing retirement of the
previous root. Other read-only installer commits do not advance it. Shutdown logs peak live charges and peak RR pin charges.
Two RR sessions holding the same cut are charged separately in the latter.

## Without an image

A database that has outgrown the budget and the scratch file is read through
the buffer pool (`--buffers`, in pages of 8 kB, 128 MB by default). Its
snapshots [read the store](#snapshots-that-read-the-store), and transactions
that write are open side by side as with an image. There are none on a standby
or with a budget of 0. Then [one session at a time](#one-at-a-time) works with
the store.

### Snapshots that read the store

The store has only the newest state of each row. So before a commit changes a
page or an index, it puts what was there aside, in memory (`store/live.rs`). A
snapshot has a number instead of rows. It reads the page, and then whatever has
been put aside since that number goes before what the page has. All else is as
with an image: writers collect their changes privately, lock rows and keys, and
have the lease only while they install their commit.

- **Reading beside a commit.** What is put aside is there before the page
  changes, and a reader looks for it after it has read the page, so it never
  takes a new row for an old one. A rollback in the store changes the pages back
  first, counts up the relation's epoch, and only then forgets. Who sees another
  epoch at the end of a page than at its beginning reads that page again.
- **Which row it is.** A row that moves keeps the number of its first place, so
  locks, EvalPlanQual and `40001` find what became of it.
- **Memory.** What no open snapshot needs is forgotten with the next commit. The
  rest may take a quarter of the budget, but at least 1 MiB. Beyond that all
  snapshots but the newest are lost, and if that isn't enough the newest one
  too. That takes a change that exceeds the write-set allowance, so nobody else
  has written then. A READ COMMITTED statement that
  loses its snapshot runs again with the lease. In REPEATABLE READ that gives
  `40001`. A cursor that a transaction goes on with, or a `COPY TO` that has
  sent rows, fails with `53200`.
- **What still needs the store alone**: changes of definitions, also of
  temporary tables, `TRUNCATE`, and a transaction whose changes exceed the
  [write-set allowance](locks.md#what-runs-privately). They wait for open
  transactions that have written, and those that come wait for them. Statements
  that only read go on beside those that add something, such as `CREATE TABLE`
  and `CREATE INDEX`. They wait for the end of others, such as `TRUNCATE`,
  `ALTER TABLE` and `DROP TABLE`, also if they read another table, and of changes
  that are too large for the memory above. The first statement of a REPEATABLE
  READ transaction waits for any change of definitions. If a
  transaction exceeds its allowance while another one waits for its rows, or two
  with earlier changes exceed theirs at once, one of the two gets `40P01`, where
  PostgreSQL has no deadlock.
- **A first snapshot.** After a start, or after a commit or a rollback that was
  too large for the memory above, there is no snapshot. The next statement that
  needs rows makes one before it runs (`Batch::revive`): it takes the lease for
  as long as it takes to read the definitions, publishes the snapshot and goes
  on like all others. If a commit waits for its sync just then, it waits for that. So nobody waits for an open transaction of a few rows. A
  new snapshot numbers the rows anew, so nobody may have locked any by the old
  numbers: it is made only while no open transaction has written or locked rows.
  Otherwise, and for the next 64 commits if the definitions don't fit the
  budget, the database goes on one at a time.
- **Back to an image.** If the database has become small enough, a commit that
  has no other writers beside it makes an image again.

`tests/isolation/unfit.py` runs the isolation suites on such a database, and
`store/live_tests.rs` compares such snapshots with images of the same commits.

### One at a time

The session with the installer lease works with the store: a statement that reads
rows waits for other statements and for open transactions that have written.
These don't hold anybody up and wait for nobody:

- **Statements that read no table**, such as `BEGIN`, `SET`, `SELECT 1` or a
  look at `pg_stat_activity`. They run on a hollow snapshot
  (`store/hollow.rs`), which has a commit number and the transactions that ran
  then, but no relations. A statement that turns out to need rows, in a function
  for example, is denied and runs again with the lease.
- **Transactions that have only read, while they wait for their client.** They
  step aside (`rattled/vacant.rs`): the transaction gives the lease back, goes
  on with a hollow snapshot and takes the lease again for its next statement.
  At READ COMMITTED that happens at once. At REPEATABLE READ and SERIALIZABLE
  it happens after 100 ms without a statement, and if somebody has committed
  by the next one, that fails with `40001`, because the rows that it should
  see are gone. So a report whose statements follow each other gets through,
  and one that pauses beside writers doesn't.

A transaction that has written keeps the lease until it ends, and so does one
that has locked rows or tables. A client that is slow to take a large result
holds up others at REPEATABLE READ, and at every level with `COPY TO`.

Waiting for the lease ends with `statement_timeout`, a cancel or the end of
the connection. Before the first statement of a transaction waits, it has the
pages loaded that its condition points to, if that is of the form `key = value`
(`engine/sought.rs`, `store/ahead.rs`). That needs no lease, so many sessions do
it at a time. The same goes for all statements of one message, up to 64 of
them. Statements that come when the transaction has the lease read from the disk
with it: the server hears of them only when it can't give the lease back any
more.

`tests/clients/vacant.py` tests all this with a budget of 1 MiB, and in `writers`
what holds once snapshots read the store.

### Commits without an image

With snapshots that read the store, a commit goes the way of one [with an
image](#locks-go-before-the-sync). [One at a time](#one-at-a-time), commits give
the lease back before their sync too, so that one sync covers many. What makes that invisible is simpler than [with an
image](#locks-go-before-the-sync): rows are read only from the store, and only
with the lease, so whoever reads sees every commit that is in the log.

1. **Whoever takes the lease for rows remembers how far the log went**
   (`Shared::enter_rows`). That is its floor, a hollow snapshot with the number
   of the newest commit and the end of its record. The answer that ends the
   transaction waits until the disk has the log up to there. That holds for a
   query by itself as well, for ROLLBACK, and for an error such as a duplicate
   key or a `40001`. Large results of a query by itself wait before their first
   part leaves. The wait is without the lease.
2. **A commit that only wrote rows** queues behind the others, gives back the
   lease and its place among the writers, and then waits for the sync. Its other
   locks, such as those of LOCK TABLE, stay until then. The rows of the store
   have no locks: whoever changes one has the lease.
3. **Everything else follows only what is published**: changes of definitions,
   VACUUM, two-phase commits, commits with notifications, SERIALIZABLE
   transactions and backups drain the queue first, with the lease. A
   SERIALIZABLE commit itself doesn't hold up others.
4. **An image only comes after a drain.** So the commits that wait have all an
   image or none of them has one, and who finds a published image finds in it
   whatever was seen without one.
5. **If the sync fails**, all databases go offline as with an image, and everyone
   whose floor waits for it gets the error.

`tests/crash/unsynced.py` cuts the log off after each kill where the last sync
ended, and compares what is left with what clients were told.

## Reproduction

On fresh disposable clusters: `python -B tests/isolation/run.py --record
--port 54591` (PostgreSQL 17 reference only), then `run.py --port 21554`
and `admission.py 21554` against rattleDB. The runner compares rows, tags,
SQLSTATEs, ReadyForQuery status and suspended portal frames, with a
three-second step timeout. In the WSL build copy with TEST_TMPDIR and
RATTLEDB_PORT set, `tests/crash/server.py readers`, `writers`, `bulk` and
`serial` cover crashes; replication convergence checks 2,400 standby
balance reads alongside two writers.

## pgbench measurements

Scale 1 TPC-B, `-c N -j 4 -T 30 -M prepared -r`, PostgreSQL 17.11's
pgbench in the reference container, a fresh cluster per binary, w15
and wave 3 alternating at each client count on a shared host. Account,
teller and branch balance sums agreed after every run (pgbench truncates
history before each run, so history covers only the last one).

| Clients | w15 TPS | Wave 3 TPS | Wave 3 END ms | Teller + branch ms |
|---|---|---|---|---|
| 1 | 136.4 | 134.2 | 3.84 | 1.16 |
| 4 | 180.7 | 187.6 | 4.34 | 13.30 |
| 16 | 166.1 | 179.8 | 4.51 | 80.53 |

Other statements took 0.6 to 1.2 ms. `END` is the WAL fsync (about
4 ms here), then still inside the installer lease. With more clients, teller
and branch UPDATEs wait for the previous writer's row lock, held until its
flush returns, as in PostgreSQL; with one branch row that bounds
throughput near 1 / 5.4 ms. [Group commit](#group-commit) can't lift that
bound. It helps where the clients write different rows (`pgbench -N`).

There it does (`pgbench -N`, scale 5, 8 s each, on the disk of an 8-core
cloud machine, one after the other on 2026-12-26, TPS; the build with group
commit is a test build without proofs):

| Clients | Before | Group commit | PostgreSQL 17.12 |
|---|---|---|---|
| 1 | 108 | 162 | 230 |
| 4 | 125 | 600 | 738 |
| 16 | 129 | 1,740 | 3,059 |
| 32 | 132 | 2,489 | 5,244 |

Since then sessions also install in groups and syncs overlap. Old and new
build in turn, median of 5 to 6 runs of 2 s, 8 shared cores of a PC, scale 5,
the log in memory (TPS; other work on the PC made single runs differ by a
third; both are test builds without proofs):

| Clients | Before | After | Before, 3 ms more per sync | After |
|---|---|---|---|---|
| 4 | 7,007 | 7,623 | 618 | 895 |
| 16 | 13,330 | 19,183 | 2,407 | 3,105 |
| 32 | 12,986 | 22,858 | 4,525 | 5,460 |

One client is as fast as before: it waits for a sync of its own in each
commit. The delayed syncs run side by side without slowing each other. A real
disk may not allow that, and then they stay one after the other.

TPC-B, where all clients also update one of the few branch rows, gains from
cheaper statements most of all, since a lock is held through what is left of
the transaction. 0.6.0-alpha before and after the work on views, row locks,
late sets and short updates; scale 50, prepared, 8 shared cores of a PC, the
log in memory, old and new in turn, two rounds of 3 s (processor time of the
server per transaction in microseconds, and TPS; both are test builds without
proofs, and other work on the PC made the rounds differ by up to a factor of 2):

| Clients | Time before | After | TPS before | After |
|---|---|---|---|---|
| 1 | 248, 297 | 204, 227 | 1,829, 2,188 | 1,598, 2,638 |
| 16 | 244, 257 | 170, 191 | 7,776, 10,646 | 9,959, 13,557 |
| 64 | 313, 311 | 194, 220 | 7,718, 12,601 | 13,449, 13,680 |
| 256 | 508, 427 | 265, 210 | 4,776, 11,311 | 10,151, 22,199 |

On that PC's disk, one round of 6 s gave 1,919 and 1,987 TPS with 16 clients,
5,138 and 5,309 with 64, and 4,341 and 8,568 with 256.

## Serializable snapshot isolation

`crates/store/src/ssi.rs` implements PostgreSQL's SSI per database
(`locks::Manager.ssi`). Only `SERIALIZABLE` transactions register, and
they read the same CSN snapshot as `REPEATABLE READ`.

* **Predicate locks (`SIReadLock`).** Heap scans and non-btree index
  probes lock the whole relation. Point lookups lock a logical
  `(relation, generation, slot)` tuple, btree scans a range of encoded
  keys. More than 64 tuples of a relation, or 64 ranges of an index,
  become one lock on all of it. `pg_locks` shows them as `SIReadLock`.
* **Conflicts.** `reader --rw--> writer` is recorded between concurrent
  transactions when a write hits a predicate lock and when a read covers
  what another transaction has written. More than 256 written tuples or
  keys count as the whole relation or index. A committed transaction
  stays tracked until no unfinished one overlaps it.
* **What fails.** `T1 --rw--> T2 --rw--> T3` raises `40001` only if T3
  committed first of the three and, when T1 is read-only, before T1's
  snapshot. The transaction that finds the structure fails, unless
  it is a reader and the pivot T2 can still abort; then T2 fails at its
  next step. A commit also dooms the active pivots that it would leave
  unsafe. DETAIL and HINT are PostgreSQL's.
* **Commit order.** `stage_commit` makes the last check before the WAL,
  under the installer lease, and takes the commit's number, so that the
  order holds within a group. The transaction counts as unfinished until
  `finalize_commit`, which runs under the same lock that publishes the
  new CSN: a transaction that begins then either sees the commit or
  finds it tracked.
* **After an error** the transaction fails at every later step, so
  `ROLLBACK TO SAVEPOINT` cannot go on without protection. PostgreSQL
  sometimes lets it, when only the statement that failed had read the
  table. A transaction that is no longer tracked fails too.
* **Differences.** Row locks are per tuple, not per heap page, so
  disjoint rows never conflict. A database tracks at most 10,000
  transactions; beyond that the one with the oldest snapshot fails with
  `40001`, where PostgreSQL summarizes old commits. When the statement
  journal overflows or snapshots are off, a commit counts as writing
  everything. `SERIALIZABLE READ ONLY DEFERRABLE` does not wait for a
  safe snapshot.

`tests/isolation/serializable.py PORT` runs random concurrent
transactions and fails if their history has a dependency cycle. Under
`REPEATABLE READ`, which allows write skew, it must find some.

## pgbench scaling on `w17-ssi`

PostgreSQL 17.11 `pgbench` (`-n -c N -j min(N,4) -T 10 -M prepared`),
default 256 MiB snapshot budget, 0 failed transactions and exact balance
sums across all four tables at both scales:

| Scale | Workload | c=1 TPS | c=4 TPS | c=16 TPS |
|---|---|---|---|---|
| 1 | select-only (`-S`) | 1,990.2 | 7,075.2 | 18,198.7 |
| 1 | TPC-B | 129.7 | 246.4 | 237.5 |
| 10 | select-only (`-S`) | 1,672.1 | 5,857.8 | 5,887.8 |
| 10 | TPC-B | 109.8 | 131.5 | 128.6 |

## Remaining work

Wave 3 must persist identities and generations in a versioned format
before replacing the bridge or sending logical edits to replicas.
The installation of rows is serial across all databases of a cluster.
