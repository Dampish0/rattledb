# Write-ahead log

## Positions and ownership

All public items are exported by `wal`. Paths are data directories (existing,
trusted, UTF-8). Run `recover(dir, &mut handler)` before `Wal::open(dir)`.
Both hold an exclusive advisory lock on the wal directory while active.
Share one writer via `Arc<Wal>`. A separate `Reader::open(dir, from)` scans
disk, so use a durability barrier before reading newly appended records.

An LSN is a byte position. `append(&Record)`, `commit(xid, prev_lsn, sync)`
and `Reader::next_record()` report the **exclusive end**. Put that value in
the page header, dirty table rec_lsn, transaction last_lsn and the following
record's prev_lsn. Zero means no predecessor. Scan starts point between
records, so passing a returned end resumes at the following record. Control
points at the **start** of a checkpoint. Zero is a valid start.

## Format

Integers are little endian. Records are contiguous and at most 4 MiB each,
including the 26-byte header. In order it contains total length u32, CRC32C
u32 (computed over the whole record with this field zero), tag u8, opaque
flags u8, xid u64 (zero for system changes), prev_lsn u64. Bodies follow.

| Tag | Body |
| --- | --- |
| 1 PageRedo | relation u32, page number u32, opaque bytes |
| 2 Commit, 3 Abort | empty |
| 4 Checkpoint | redo_lsn u64, next_xid u64, next_rel u32, two u32 counts, dirty entries (u32,u32,u64), active entries (u64,u64) |
| 5 Logical | opaque bytes |
| 6 Compensation | original record start u64, undo_next_lsn u64 |
| 7 CommitAt | v2 commit, u64 microseconds since 2000-01-01 UTC |
| 8 RestorePoint | v1 marker, 1 to 63 UTF-8 bytes, xid zero |
| 9 Padding | v1 switch filler, zero bytes to frame end, xid zero |
| 10 Needs | u64, the bits of the [features](#needed-features) that the log and the files may use from here on, xid zero |

Tag 2 remains readable and has no timestamp. Store writers now emit tag
7. Upgrade all nodes together before writing these records. Old readers
reject the new tags with 0A000. No catalog version changes; control
moved to version 2 (below).
The [archive and backup formats](backup.md) wrap this same byte stream.

Unknown tags with valid CRCs fail startup. Reserve 11 through 255. A bad CRC,
impossible length, short read or zero header ends the valid prefix. I/O errors
propagate. A published checkpoint must be present and intact. Startup trusts
the prefix made durable by that checkpoint. The writer truncates the partial
last segment to the valid end and re-extends with zeros, deletes any later
segments and syncs before reuse.

Segments are named `wal/{start:016X}`. Default size is 64 MiB. Keep a custom
size (1 KiB to 1 GiB) fixed across Wal and Reader `with_segment_size` calls
and `recover_with_segment_size(dir, size, handler)`. New files are extended
with set_len (zero-filled, potentially sparse). A sync that also has to record
new blocks of the file takes about twice as long, so the zeros are written and
synced beforehand: a thread of the server (`Store::reserve_log`) prepares the
next segment as `wal/spare.tmp`, 1 MiB at a time and a third faster than the
log grows, and renames it to `wal/spare` when it is complete. The write that
begins a segment renames that into place. Without one, as after a start or
with segments below 16 MiB, a write that reaches a new 1 MiB piece of the file
fills that with zeros itself. A start deletes both files: after a crash of the
system the spare one may already have records in it. M2 retains history because
active undo chains and compensation records can reach behind redo. Delete
obsolete segments once retention tracking exists. No recycling.

## Durability

`append_two` adds two records that belong together under one lock, with nothing
between them. Neither may end a transaction. The flush leader takes the pending
bytes under a mutex and releases it before I/O, so other threads can append
while it writes. It brings the buffer back empty, for the next bytes, if that is
no larger than 1 MiB. A segment that is full by
then is synced at once, and so is the directory after a new name. Then the
leader syncs the newest segment. When the sync is done, it names the next
leader, for all whose records it didn't write, and it tells each waiter what
became of its records: they are on disk, or the write failed. Nobody else is
woken: a broadcast would have all of them queue for the mutex, only for most
to go back to sleep. Pending bytes and the current batch are each bounded by
the record cap.

So several syncs can be at work at once, up to eight (`wal/src/pace.rs`). With
one at a time, whoever commits during a sync waits for the rest of it and then
for its own. Many disks, above all those behind a network, do several at once
as fast as one, so there the next sync begins a quarter of a sync after the
last. Other disks do them one after the other. The log measures how long a sync
takes alone and beside others, and overlaps them only while that costs less
than half a sync. It tries the other way for 8 of 256 syncs. A disk that syncs
in less than 200 microseconds always gets one at a time. Hardly anybody commits
during such a short one, so there a batch that holds only one commit or abort
decision waits 75 microseconds for others.

`flushed_lsn` moves over the syncs in the order of the log, whichever ends
first, so no commit is answered while a record before it can still be lost.
Each sync at work has the segment open for itself, because Linux reports a
failed write only once for each open file.

An append that finds no room among the pending bytes writes them to the file,
but doesn't wait for a sync: `flushed_lsn` stays where it was, and whoever needs
those records on disk still calls `flush_to`, which syncs them. So a load
isn't held up every 4 MiB. Such a write does sync once more than 16 MiB came
together, and always when it fills a segment. So only the newest segment can
hold bytes that aren't synced, and a crash loses at most its end, where
recovery stops as after any torn batch.

A thread of the server (`Store::follow_log`) syncs the log behind such a load
as soon as the files have 4 MiB more than the syncs at work cover. While it
runs, the load only syncs by itself once more than 48 MiB aren't on disk, or
when it fills a segment.

On any batch write or sync error, stop serving and investigate the storage
failure. All further work on that handle fails, including earlier waiters.
Never retry fsync to declare those bytes durable. Async commits can be lost.
The server should periodically call `flush_to(end_lsn()?)` and do so before
shutdown. Drop does no I/O. Before writing any page, flush to its page LSN.

## Fuzzy checkpoints

The server's usual checkpoint isn't one of these: see below.

1. Write back pages in the background under the WAL rule. Sync data files
   before excluding their pages from the dirty table. Retain the earliest
   still-needed end for a page dirtied again during writeback. Arrange for
   first changes after a checkpoint to carry full page images for torn pages.
2. Under the caller's short metadata lock capture `at = wal.end_lsn()?`,
   dirty pages, active transactions and allocation counters consistently.
   Include every append through at. Choose a redo **start boundary** at or
   before the oldest dirty record's start and all unsynced logical changes
   and inverses. With none outstanding, use at. Zero is conservative.
3. Serialize checkpoint attempts. `begin_checkpoint(&wal, at,
   Kind::Checkpoint { ... }, prune)` appends the record under that lock, so
   that no writer gets in between; it waits for no disk. Retry from a new
   snapshot on 40001. Release the lock and call `finish_checkpoint`. Writers
   can continue meanwhile. Only after its flush succeeds does the checkpoint
   replace krait.control via a synced temporary file, rename and directory
   fsync. Unpublished checkpoints are ignored.
4. Control stores magic, version, both start pointers, a clean flag and CRC32C.
   Missing means scan from zero. Version 2 (37 bytes) adds the commit
   time of the last commit through the checkpoint, so archive recovery can
   refuse time targets before a backup's end. The WAL writer tracks it from
   that value and the records after it. The flag is advisory. Only set it via
   `Wal::restart_from` after quiescing and syncing everything. Clear before
   accepting writes. While a `Wal` is open, only it writes the file, so that
   nobody loses the needed features. Recovery always checks WAL regardless of the flag.

The server has a thread for checkpoints, one for each 1 GiB of WAL
(`Store::tend`; `--checkpoint-distance` sets another amount):

1. It waits until no writer is active, and logs the checkpoint record there,
   with that same place as the start of recovery and no dirty pages. From here
   on the first change of each page logs the whole page again. Writers wait
   only for this step, which needs no disk.
2. Beside the writers it writes the pages that were dirty at that point, in
   the order of the files, 128 at a time, and syncs them. It spreads them over
   the next 80 % of the distance, by how far the log has come, so that the
   commits' syncs find the disk free. When nobody writes, it goes on every 100
   ms. A page may have been changed again by then; the log has that.
3. When all of them are on disk, `krait.control` gets the position of the
   record. Until then recovery starts at the checkpoint before, and passes
   this one by.

So the record promises something that isn't true yet, but nobody believes it
before the control file names it. A standby that meets the record writes back
all of its own pages first, as before. Another checkpoint that is made during
step 2, as by `BASE_BACKUP`, takes its place.

A writer makes a checkpoint itself, with the others waiting, only when three
times as much has come together. Both count from where recovery would start. `CHECKPOINT`
works like the thread (`Store::checkpoint_soon`), but doesn't spread the pages,
and waits for at most a second for the writer. A pool of fewer than 64 pages is
written during step 1. While one transaction stays active longer, and in a transaction
block, the checkpoint is fuzzy, and recovery still starts at the one before.

That distance decides how much a small commit logs. The first change of a page
after a checkpoint carries the whole page, so with 16 MiB between checkpoints
a commit that updates one random row of a large table logged about 8 kB, and
500 bytes with 256 MiB. With 1 GiB instead of 256 MiB, TPC-B at scale 50 made
13 to 25 % more transactions per second from 16 clients up. In return recovery
has more to read. Killed in the middle of that load, the server was ready again
after 2 seconds with 256 MiB, 5 to 6 with 512 MiB and 5 to 7.5 with 1 GiB, and
PostgreSQL with `max_wal_size` at 1 GB after 5. After a crash during step 2
recovery reads up to nearly twice the distance, as in PostgreSQL.

### Control file versions

All integers are little-endian. Bytes 0-3 magic 0x4b524149, 4-7 version,
8-15 checkpoint LSN, 16-23 redo LSN, 24 clean flag. Version 1 ends with
CRC32C over bytes 0-24 (29 bytes). Version 2 adds bytes 25-32, the last
commit time in microseconds since 2000-01-01 UTC (all ones: unknown, for
example after legacy tag 2 commits), then CRC32C over bytes 0-32 (37 bytes).

Version 3 has the version 2 layout and marks the multi-database format
([databases](databases.md)): system heap rows may carry tags 2 and 3 and
the catalog may hold tags 200 and 201. No WAL record changed; database
membership travels in ordinary system heap page records.

Version 4 has the same bytes 0-32, then the needed features as u64 (33-40),
the noted features as u64 (41-48) and CRC32C over bytes 0-48 (53 bytes). It is
written only when one of the two isn't zero. Until then the file is version 3,
byte for byte as before, and 0.6.0 opens the directory.

Upgrade: this build reads all four versions, treats a version 1 commit
time as unknown and rewrites control as version 3, or 4 with features, at
every start, before accepting writes. The first start of a version 1 or 2 directory moves its
single database to database `rattledb` (OID 16384, as the old build
reported) by rewriting its system heap rows in one WAL-logged
transaction, and creates template1, template0 and postgres beside it
([databases](databases.md#format-version-upgrade-and-downgrade)). Downgrade is not supported and fails closed: version 2
builds reject version 3 ("invalid control file magic or version"), and
version 1 builds reject a 37-byte control file ("wrong control file
length"), instead of opening a directory whose catalog, archive, backup or
WAL state they cannot honour. Restore an earlier build only from a backup
taken by that build.

### Needed features

A new form of data gets a bit, not a new version of the control file. The bits
are `Feature` in `crates/wal/src/features.rs`:

| Bit | Feature | Read by this build |
| --- | --- | --- |
| 0 | fills: values that an UPDATE gave a column [without writing the rows](fills.md#the-same-value-in-a-new-column) | yes, since the first such UPDATE |
| 1 | [packed long values](store.md#packed-values) | yes, since the first long value that saves an eighth of its room |
| 2 | [short time keys](indexes.md#short-keys-of-dates-and-times) in indexes | yes, since the first index on a date or time that 0.7.0 builds |
| 3 | [packed page images](#packed-page-images) in the log | yes, since the first transaction with `wal_compression` on |

Before the first byte of a new form can reach the log or a file, the writer
calls `Store::need`. The first call for a feature takes these steps, and later
ones read one atomic:

1. Log tag 10 with the bit, and sync the log.
2. Replace the control file by one that has the bit: temporary file, sync,
   rename, sync of the directory.
3. Return. Only now may something use the form.

A server that is killed between 1 and 2 finds the record when it starts and
does step 2 then. In that case, or if the caller rolls back, the directory has
a bit that nothing uses, which harms nothing. Bits are never taken back. A
checkpoint waits for a running `need`, so a record that recovery no longer
reads always has its bit in the file.

* A standby writes the bit to its own control file as soon as the record is in
  its log, before it changes a page. `Store::need` is an error there (55000).
* A base backup has the bits from before its start in its control file, and those
  that are set while it is copied in its log. Recovery from an archive has a
  bit only if it passes the record.
* A build that lacks a needed feature refuses the directory, the log and the
  backup with 55000, `database files are incompatible with server`. The detail
  names the bits, and nothing has been changed. It says the same of a
  control file with a version after 4.
* The noted features are for derived data that may be missing or stale. A build that
  doesn't know one opens the directory, but clears the bit on disk before it
  changes anything else. There is none yet.

0.6.0 refuses a version 4 file with `wrong control file length`, and a
log with tag 10 with `unknown WAL record type 10`. As a standby it stops at the
record and keeps what it has. So upgrade the standbys before the primary.

### Packed page images

The first change of a page after a checkpoint logs all of it, 8 kB, and most of
the log of scattered small changes is that. With
[`wal_compression`](settings.md#wal_compression) on, such an image is packed if
that saves a sixteenth of the page. It is off by default.

The payload of a PageRedo record is then:

| Bytes | Content |
| --- | --- |
| 1 | 9 |
| 1 | the tag that it would have as it is: 6 for a [page of rows](storage.md), 32, 33, 34, 37, 38, 42 or 44 for one of an [index](btree.md) |
| | the page in the form of [packed values](store.md#packed-values), to the end of the record |

All images of a page are packed, those of loads, new indexes and rollbacks too.
What reads the log, which is recovery, standbys and base backups, unpacks an
image before it applies it, and skips it before that if the page has a newer
state (`crates/store/src/images.rs`). An image is unpacked into the room of one
page. Bytes that don't make exactly one page are a damaged log, XX001.

Feature 3 is set when the first transaction begins to write with the setting
on, not with the first image, since images are also made by threads that can't wait
for a sync. A small commit packs up to 512 images before it is its
turn to commit, so that it doesn't hold up others with them.

The records of runs of rows and pairs ([row store](store.md)) are new in
0.5.0. They travel inside Logical and PageRedo records, whose format stays the
same. A standby or a restored copy of an older build stops at the first one
instead of guessing, so upgrade the standbys before the primary.

## Recovery

Analysis seeds the transaction and dirty tables from control's checkpoint,
then scans to the valid end. Redo repeats history, including losers. It
scans from redo_lsn for logical actions and CLRs and delivers page changes
starting at the minimum rec_lsn. Check the page LSN and skip changes already
applied. The store keeps the pages that redo changes in memory, as many as its
pool has frames but at least 1024, and writes them back when it needs the room
and at the end: small commits change the same pages again and again, in no
order. A crash meanwhile does no harm, since the next recovery starts at the
same checkpoint.

A long log is replayed by several threads. The first one reads the log and
decides, in its order, everything that isn't a change of one page:
transactions, new relations and the length of files, index inverses. The log is
read 1 MiB at a time (`wal/src/scan.rs`), and up to two threads compare the
checksums of whole pieces. The first bad record in the order of the log ends it,
and nothing that was read ahead after that counts, not even an I/O error. Page
changes go to up to six threads in batches of 256 KiB (`store/src/redo.rs`).
Each has the pages of its own, chosen by relation and block, with its share of
the memory above and its own file handles, so every page sees its changes in the
order of the log. Compensations in the log are such changes too. Of several
errors the one with the lowest LSN is reported, as one thread would have done.
`redone` waits for all threads before the log is written to again, and undo then
runs in the first thread alone. With eight CPUs, five threads change pages
and two check; with two CPUs, one changes pages; with one CPU, or for less than
1 MiB of page changes and 4 MiB of log, there are no extra threads.

Both happen in one scan, record by record: redo needs neither the losers nor
the end of the log. The checkpoint's own record is read first, and what lies
between redo_lsn and its end is only repeated. Before the scan the log is
synced from redo_lsn on, since a killed server may have written more than it
synced, and pages may only reach their files after the log that changed them.
`recover_and_open` hands over the writer that logged the undo, which knows the
end of the log and the last commit time, so that nobody reads the log again.

`redo` gets a `View`, whose payload stays in the reader's buffer unless another
thread is to apply it. A change of
one index entry is done in the page (`btree::redo`), as is a change of one row
(`storage::redo`), and gives the same bytes as `apply`. A record with the whole
page needs nothing from the file, so the old page isn't read.

### A log that lost its end

The log ends at the first record that isn't whole, which is right after a crash:
nothing behind it was confirmed. But if a file of `wal/` was removed, or a disk
loses or changes what it had synced, the log ends too early as well, and commits
are missing. Pages tell the difference: one only goes to its file after the log
up to its LSN is on disk. So after recovery `DataFiles` remembers where the log
ended, and a page with a later LSN is refused with `XX001`, a detail with both
positions and the hint to restore a backup. The server's log says so once. An
image reads every page, so with images it is noticed right after the start. The
check compares two numbers for each page that is read from disk.

Three kinds of pages are newer than that and right: those that this server has
written since, for which there is a bit for each block, those that redo has
replaced by a whole page of the log, and those of a new relation file. A standby
flushes what it receives before it replays it, so the rule holds there, too, and
after a promotion.

It can't tell everything. If no page with a later change had reached its file,
the directory is an older but consistent state, and nothing shows what is
missing. Without an image only pages that somebody reads are compared. And
once the log has grown past the position again and the server starts anew, a
page that nobody has read since looks like any other.

Make logical changes repeatable. Account for opaque catalog ID
allocations separately from the report's checkpoint and visible ID bounds.

Only if losers remain, index their record boundaries for backwards lookup,
scanning from where the first of them began (from the redo boundary if the
checkpoint names one), and again from zero if a chain leads behind it
and the checkpoint had no `prune` flag. The store's boundary covers all chains. Follow each
prev_lsn strictly backwards within its xid. M2 assumes independent loser
chains (single writer). The handler decides which records have row inverses.
A normal Abort means rollback has already been logged by the caller.

Before applying an inverse, append and flush a redo-only compensation log
record (CLR) referencing the original and its predecessor. A handler that takes
batches gets up to 1024 inverses, of up to 1 MiB of log, for one flush. On restart redo
replays the inverse even for aborted transactions. Undo skips the compensated
step by following undo_next_lsn. The default `compensate` calls
`undo(original_end, &original)`. Override it for page updates to check and
install the CLR end as the new page LSN. A crash between CLR and callback
is safe with this check or an idempotent logical inverse. Finish each chain
with Abort and flush all aborts before returning. Callback errors stop
recovery. Keep the cluster offline until recovery succeeds.
