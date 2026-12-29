# Durable store

Depend on `//crates/store` and `//crates/types`. All fallible calls return
`Result<T, types::SqlError>`. The table gives the success type.

| Call | T |
| --- | --- |
| `Store::open(dir: &str, options: Options)` | Store |
| `store.begin()` | Txn |
| `store.checkpoint()`, `store.close()` | () |
| `tx.create_relation()` | u32 |
| `tx.drop_relation(rel)` | () |
| `tx.catalog_put(key, &[u8])`, `tx.catalog_delete(key)` | () |
| `tx.catalog_scan()` | Vec<(u32, Vec<u8>)> |
| `tx.insert(rel, &[Value])`, `tx.update(rel, tid, &[Value])` | Tid |
| `tx.delete(rel, tid)` | () |
| `tx.get(rel, tid)` | Option<Vec<Value>> |
| `tx.scan(rel)` | Vec<(Tid, Vec<Value>)> |
| `tx.rollback_to(mark)`, `tx.commit()`, `tx.abort()` | () |
| `encode_row(&[Value])`, `decode_row(&[u8])` | Vec<u8>, Vec<Value> respectively |
| `store.in_space(id)`, `store.space()` | Store handle on database `id`, u32 |
| `tx.catalog_put_shared(key, &[u8])`, `tx.catalog_oid()` | (), u32 |
| `tx.copy_space(template, target)`, `tx.drop_space(id)` | () |
| `store.space_bytes(id)` | u64 |

## Databases

A store handle is bound to one database (*space*); `Store::open` returns
`postgres` (5). `in_space` gives another handle on the same files, WAL,
buffer pool and transaction reservation. Relation ids and catalog keys
are logical within the handle's space; the store maps each relation to a
cluster-unique physical file through system heap tag 2, and keys catalog
entries by space through tag 3 (space 0 is shared). `catalog_put_shared`
writes the shared partition, and `Txn::wrote_shared` reports it so the
server can reload other databases. `copy_space` registers a fresh
physical relation per template relation, copies every page as a
redo-only full image and copies the template's catalog partition;
`drop_space` deletes them and unlinks the files after the durable
commit. `postgres` keeps the pre-databases tags 0 and 1. See
[databases](databases.md).

## Engine port

Use one store per directory. The store holds the cluster lock. Both readers
and writers take the single transaction reservation. Keep an owned
`Option<Txn>` on the engine. A second begin on the same thread would wait
for itself. At startup scan the catalog and reconstruct table definitions.
Rebuild primary key sets from `scan`. The engine still owns expression
serialization, defaults, constraints and any caches.

Start a transaction per Query message. Before each statement call the
infallible `let mark = tx.mark()`. On failure call `tx.rollback_to(mark)`
and revert any corresponding cache changes. End the batch with commit or
abort. For SQL COMMIT or ROLLBACK inside a batch, finish the old transaction
and begin another. Finish calls take `&mut self` and release the reservation
immediately on success. A stale savepoint gives 3B001.

Use the returned relation id as the table OID. Put the definition under
that key in the same transaction. Delete both on DROP. Keys are independent
of the registry. Put replaces an existing entry and deleting a missing key
succeeds. A large value takes [several rows](catalog.md). A table row may
encode to 1 GB (0x3fffffff bytes, 54000 above it); longer than 8160 bytes it
takes several tuples (see Long rows). TIDs are `(u32, u16)`. Scan materializes rows
in TID order so mutations cannot revisit moved rows. Always retain the
new TID from update. Deleted slots are immediately reusable.

Call abort after a failed append. If rollback fails or a writer is
abandoned, drop all handles and reopen for recovery. A failed durability
barrier after appending Commit gives 08007 and shuts the handle down.
The device may have persisted the decision despite the error. Recovery
determines the outcome. Never retry a failed sync to declare success.
Post-commit unlink failure leaves a file for startup cleanup.

## Formats and ordering

All integers are little endian. Rows begin with version 1 (u8) and a u32
column count. Tags 0, 1 and 2 mean NULL, false and true. Tags 3 through
7 carry i32, i64, raw f64 bits, u32 length plus UTF-8 bytes, or i128
mantissa and u32 scale. The decoder rejects unknown tags, truncation,
invalid UTF-8 and trailing bytes. Float payloads and numeric scale survive.
A table row is version 2: the writing transaction's id (u32) takes the place
of the column count.

### Long rows

A row of a user table that encodes to more than 8160 bytes is split inside its
own heap (`crates/store/src/spill.rs`). There is no second relation. Its long
values are [packed](#packed-values) before that. A shorter row is one tuple.

* Head: 3, the row's length (u32), the first part's address (u32 block, u16
  slot), then the first bytes of the row, at least 5 so that it holds the
  `xmin`. The head's address is the row's address: indexes, `ctid` and
  snapshots see no other.
* Part: 4, the next part's address (0xffffffff, 0xffff in the last), then the
  following bytes.

The joined bytes are the row as version 2 encodes it. Parts are written last
to first, then the head, each as an ordinary logged tuple edit, so undo,
recovery, replication and database copies treat them like any row. An update
writes new parts, changes the head, then removes the old parts. A chain that
does not add up to the head's length, or that names a missing or other tuple,
gives XX001.

A build without long rows opens such a directory and reports the table as
invalid (XX001) when it reads a head or a part. Directories without long rows
are unchanged.

No free space map outlives the process. After a restart the heap learns its
pages' room again ([storage](storage.md#free-space)), that of a large one in the
background with `store.survey_wanted`.

### Packed values

A `text`, `varchar`, `bytea`, `json` or `jsonb` value of 2,000 bytes or more is
packed (`crates/store/src/codec.rs`, `crates/pack`) if that saves an eighth of it.
It is the same in the heap, in the log, on standbys and in the image in memory:

| Bytes | Content |
| --- | --- |
| 1 | tag 61 |
| 1 | the tag that the value would have as it is: 6, 15, 16 or 22, and 128 more for a text of ASCII letters only |
| 4 | how many bytes the value has |
| 4 | how many bytes follow |
| | the packed bytes |

The packed bytes are a list of steps. Each has a byte with two numbers of four
bits: how many bytes to copy from here, and how many after that from the value
so far, less four. 15 says that more follows, in bytes that add up until one is
not 255. Then come the bytes to copy from here, and how far back the others
begin (u16). The last step has no second part, and may have no bytes either. There is no other compression
on top, such as of single letters: unpacking takes about 1 ms per megabyte.

Reading a packed value checks each length against what is there and against
the length of the value, which limits the memory before any is taken. Bytes that don't
add up give XX001.

A value is unpacked when a query needs its bytes. Columns that a query doesn't
read are skipped, and `length`, `octet_length` and `IS NULL` of a column in a query
that works on [arrays](columns.md) take the length from the row. An `UPDATE` that
leaves a long value as it is copies the stored bytes, and a `DELETE` reads only
the columns that a key, a condition or somebody else needs. Indexes hold keys as
they are, not packed.

`INSERT ... SELECT`, `CREATE TABLE AS` and materialized views pass a long value on
as it is stored (`crates/store/src/kept.rs`, `crates/engine/src/query/passing.rs`) if
the query reads one table and gives the column itself, for a column of the same type
that nothing looks at first. The row then has an empty text in its place, and
beside it the stored row and where in it the value is. Sorting, grouping, `DISTINCT`,
`LIMIT`, row triggers, `RETURNING`, row security, partitions and serializable
transactions take the usual way, which unpacks it and packs it again.

A long value that isn't packed passes in the same way, since to try it again would
be in vain. One of 16 is tried all the same, as those from before 0.7.0 or of a
column with the storage `EXTERNAL` may pack. Once one does, the others of the same
thousand rows or so are tried too.

`ALTER TABLE ... ALTER COLUMN ... SET STORAGE EXTERNAL` or `PLAIN` leaves the
values that are written from then on unpacked, but for packed ones that `INSERT ...
SELECT` passes on, as in PostgreSQL. A value that is there changes when it is next set,
and so does one of a directory from before 0.7.0. `VACUUM FULL` copies rows as they are.

The first packed value marks the directory as one that needs a server which can
read it. A directory that has none yet can still be opened by an older one.

### Fills

New values for a whole column are kept beside the rows, in heaps of their own: [fills](fills.md).

## Many rows at once

A transaction keeps its changes to itself until COMMIT puts them into the store
(the replay), one transaction at a time. What doesn't depend on others is done
before its turn comes. `Txn::prebuild` (`prebuilt.rs`) makes the heap pages of a
load of 1,000 rows or more, their log frames, the records that take its index
entries back, the leaves for the snapshot image and, for an index that is new or
has less than one entry for eight new ones, the index's leaves. The row
addresses in all this are a guess. Under the lease `apply_load` logs the pages
and hands them over. If others have added pages to the table meanwhile, it
moves the addresses by as many and makes the frames and leaves again; if
anything else has changed, the rows go in as before.

Many rows of an INSERT are one edit too (`Txn::press`, `bulk.rs`): the rows as they are
stored, and for each index the encoded keys in their order. Blocks that a command
writes one after the other are joined at COMMIT, so that a new index is written once. If
an index still has the content that `Txn::prebuild` saw, its finished leaves are only logged
and put into the buffer pool (`Btree::refill`), without a look at the keys. So 1,000,000 rows with two
indexes hold the lease for about 0.1 s.

Rows that a transaction removes together leave the store page by page and leaf
by leaf (`removals.rs`), with one record for each page.

An UPDATE that changes many rows ([dml](dml.md#many-rows)) is one
edit: the new rows by address, encoded once (`Txn::renew_rows`, `renewals.rs`). The
transaction's own view and the snapshot image take it leaf by leaf. A table of
which a large share changes gets a new file at COMMIT (`relay.rs`), and those
of its indexes that need one are made side by side. If the finished pages would take
more than half of the transaction's memory limit, or if few rows change, the rows
go into the store page by page: as few rows as possible leave a page that can't hold
them all and are put elsewhere first, then the page is written once, then the
indexes hear where those rows are now. To take the edit back, the log has the
old bytes of each row, as for single ones, and of a page first those of the rows
that left it: undo goes backwards, and finds room for them only when the others
are as short as before. PREPARE TRANSACTION spells the edit
out row by row, so its format is the same as before.

If the UPDATE sets a column of an index, the edit also has that index's old entries, as
the addresses of the rows, and the new ones, sorted (`turns.rs`). A row whose key stays
the same has neither. The transaction's own view and the image lose the old entries leaf by leaf, as for a
DELETE, and take the new ones in their order, as for an INSERT. If the table keeps its file,
an index of which one entry in 128 changes, and at least 1,000, gets a new file of its own
at COMMIT; what others commit to the index while it is made is put into it under the
lease. Otherwise the store's index is changed in the order of its keys.

A DELETE of a large part of a table is one edit as well (`Txn::erase_rows`,
`erasures.rs`). It has the addresses of the rows, a bitmap of them, and the image that
still has the rows, from which their keys can be read if anybody needs one. A private set
drops the rows and all index entries that lead to them by address: several threads go
through a part of the leaves each, keep those that lose nothing, and pack what is left of
the others. At COMMIT the table mostly gets a new file, as above; otherwise the rows leave
page by page. PREPARE TRANSACTION spells this edit out, too.

An UPDATE that gives all rows the same value in a column that they don't hold yet
changes only the table's definition ([dml](fills.md#the-same-value-in-a-new-column)).
For that it has to know which rows are longer (`widths.rs`). ADD COLUMN notes on
the table's leaves up to which version no row has more than so many values, and
each leaf knows its newest version, so only leaves that changed since are read.
After a restart nothing is noted. The first such UPDATE then looks at all rows once, and
notes it if none is longer.

TRUNCATE, and an ALTER TABLE that writes every row, give a table of about 1,000
rows or more and its indexes new, empty files (`renew.rs`), as the first two
steps of `VACUUM FULL` do. If prepared transactions are enabled, TRUNCATE
removes the rows one by one, since a prepared transaction can only keep
changes of rows.

An ALTER TABLE that gives each row another value in one column, a new column or
one less (`engine/src/remake.rs`) makes the new rows of such a table from the bytes
of the old ones: only the columns that the expression reads are decoded, and one
value is put in, replaced or left out (`Patch` in `store/src/remake.rs`). Several
threads take a part of the table's image each if the expression may run in any order.
All rows are one edit, `Edit::Block`. Nobody else has the table and its file is new
and empty, so every row gets its final address at once, page after page from the
first. An index that doesn't depend on the column keeps its entries: the new
addresses rise as the old ones do, so they are copied in their order with the
new address in each. An entry without a row stops the command with `XX002`. The
other indexes are built from the new rows. A row of several pages has no place
ahead, so a table that has one gets its rows one by one. The pages are made,
logged and handed over 1,024 at a time. The log has the same records as for
TRUNCATE and `VACUUM FULL`, so recovery and a standby know nothing of all this.

## VACUUM

Plain `VACUUM` runs beside writers: it reads from a snapshot in short steps and
takes the writer's place only to free index pages, a few at a time, and to
store what it counted. `tx.survey_relation` reads the heap page by page and
notes the free room. `tx.emptied` finds the empty leaves of each index of the
table, and `Store::sweep_index` takes them out, 32 in one transaction, for later
splits to use ([btree](btree.md#pages-used-again)); `INDEX_CLEANUP off` leaves
that out. If a TRUNCATE or an ALTER TABLE gives the table a new file meanwhile,
the old one is left alone. The heap is not written. Each step of a sweep is redo-only, like a split, and stays
whatever becomes of the transaction.

Whoever reads pages while others write holds the state lock for each page: with
very few buffers a writer may need all but that one.

`VACUUM FULL` of a table keeps out only that table's readers and writers. Its
private transaction clears the table and puts the same rows in again, with the
bytes of their `xmin` (`rewrite_privately` in `renewing.rs`). Before a commit
takes the writer's place, the new files of every table that it clears are made
in memory, heap pages and index leaves, for file numbers that are taken ahead;
if the commit fails, those numbers stay unused. In the writer's place the pages
are only logged and handed over, and whatever isn't as it was foreseen is made
again. TRUNCATE, `REINDEX`, `CREATE INDEX` and an ALTER TABLE that writes every row
commit in the same way.

A table that doesn't fit in a private write set is rewritten in place.
`tx.rewrite_relation(rel, indexes)` (`vacuum.rs`) does that in one
transaction, under the engine's exclusion of other writers. It:

1. gives the table's OID a new, empty physical file (the drop and the create
   of a relation membership, each an ordinary system heap edit);
2. writes the rows into it in the order of their addresses, long rows split
   anew, the bytes of each row unchanged, so `xmin` stays. A page is filled in
   memory and logged once as a redo-only full image, as a database copy does;
3. for each index, reads its (key, address) pairs in order, maps each address
   to the row's new one and builds a new tree into a new file under the
   index's OID. An entry without a row stops the command with `XX002`.

No record type, page type or file format is new. Before the commit record the
old files are untouched: a rollback, or recovery after a kill, restores the old
membership and removes the new files. After it the new files hold everything
(the images are in the WAL ahead of the commit, and the directory is synced),
and the old files go, at the latest at the next start. A standby or a restored
base backup replays the same records as for any create and drop. The snapshot
image names rows by address, so the commit drops the relation and its indexes
from it and reads the new files. An older image that a reader still holds is
kept, as it names no file. A transaction with
an older snapshot cannot write at an old address, and a cursor remembers which
files its rows came from: both give `40001`.

The new files are written before the old ones go, so the command needs room
for both, plus the WAL, and memory for one entry per row and per index entry.

System heap 1 stores a tag and u32 key followed by bytes. Tag 0 registers
a live relation with an empty value. Tag 1 holds opaque engine metadata.
Both use the same heap, redo and undo as user tables.

Logical WAL payloads have seven tag values. Tags 5 and 6 are new in
0.5.0, as is PageOp tag 8: a build that doesn't know them refuses to recover
a log that holds them.

* 0 followed by u32 OID reserves an id, starting at 16384. Append this
  xid-zero record before creating the file. An aborted create consumes an
  id. Nothing waits for the disk here: if the record is lost, so is every
  later record of the relation. A transaction that created files syncs the
  base directory once, before it appends Commit.
* 1 followed by relation u32, block u32, slot u16 and old slot count u16
  records a vacant slot.
* 2 has the same header followed by the former tuple bytes.
* 3 and 4 undo one added or removed index pair ([B+tree](btree.md)).
* 5 followed by relation u32, block u32, old slot count u16 and the vacant
  slots taken, u16 each, records a page before a run of new rows.
* 6 followed by relation u32, the index specification as in 3 and stored
  keys with a u16 length each records a run of added pairs.

The transaction links each row change to the preceding logical record or
CLR. A page move has two changes. Heap callbacks append logical undo once
per changed page before its xid-zero PageRedo operations, even for full
images. It and the first of these go to the log in one step
(`Wal::append_two`) unless that is an image. An image made
[before the lease](storage.md#pages-before-the-gate) shows the page before the
change and comes first of all. A failed append can leave any prefix. Undo restores the original
slot and releases an appended line pointer so a previous shrink can be
undone. Both a missing forward change and a repeated inverse are safe.

Runtime rollback appends a redo image then a CLR carrying the original
record start and previous end. Restart uses PageOp tag 7 for compact
inverse redo (slot, old count, length as u16 each, then bytes, with length
65535 denoting vacancy), and tag 8 for a run. The retained log covers the original page image.
Recovery forces groups of at most 128 inverse/CLR pairs before applying
them. Page LSN checks make repeated recovery safe. Abort ends a completed
undo chain. A partial rollback leaves the CLR chain for subsequent undo.

Dropping only hides a heap and deletes the registry row until commit.
Always force a drop commit before discarding frames and unlinking. A
rolled-back create needs no such wait, and removals never sync the
directory: a power loss can bring a file back or lose one that no
committed row registers. Startup skips redo for absent files, then checks that every live
registration has a file and removes unregistered files. OIDs never alias
those old WAL references.

## Checkpoints and restart

`Options::default()` selects 256 frames, 64 MiB WAL segments, synchronous
commit and a 1 GiB checkpoint trigger. Set `frames` to at least two for
moving updates. Keep `segment_size` fixed across opens. Set
`checkpoint_bytes` to zero for explicit checkpoints only. The byte trigger
runs at begin. With `synchronous_commit = false` a crash may lose recent
commits. Eviction, subsequent synchronous work, checkpoints and close
drive WAL flushes. There is no timer thread.

An active checkpoint retains the last quiescent writeback boundary.
The dirty table includes first changes since that boundary, even after
eviction. The active xid and last link allow undo across checkpoints.
A quiescent checkpoint flushes the pool under the writer lock and syncs
every live relation file written since its last sync before advancing the
boundary. Both set the
full-image horizon and release the writer lock for WAL publication.
Retry on concurrent append. Checkpoint flag bit 0 means the redo boundary
also covers every undo and CLR reference. After durable control publication
delete whole segments ending at or before that boundary and sync wal/.

The undo of index pairs runs after recovery through the regular writer. If the
pool has fewer than 1024 frames, it gets a pool of that size for itself. In a
small one, nearly every page that has to leave waits for a sync of the log.

Open always recovers, including after clean shutdown. It reports analysis,
redo, undo, CLR replay, WAL end and total open microseconds on stderr.
Finish all transactions before consuming the store with close. Close
checkpoints and marks control clean. Dropping alone does no shutdown I/O.

## SIGKILL workload

In the WSL build copy, with TEST_TMPDIR set to an existing scratch directory,
run the following commands.

```sh
bazel build //tests/crash:crashload
bash tests/crash/run.sh
bash tests/crash/run.sh 50 --tiny
```

Each run keeps one cluster across kills and leaves the last logs in the
printed scratch directory. Tiny uses two frames, 16 KiB segments and a
128 KiB trigger. PLAN precedes commit and ACK follows its return. The
driver accepts the last ACK or exactly its outstanding PLAN, carrying the
verified baseline forward even if the next writer dies before output.
The account marker holds the commit sequence. Every 256th commit rotates
history and records 2048 transfers. Verification recomputes every transfer
since rotation, both balances, the conserved sum and the full logical
checksum. Recovery timings cover open and exclude invariant checking.
