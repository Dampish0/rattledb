# Pages, heap files and the buffer pool

Depend on `//crates/storage`. Fallible operations return `Result<T, types::SqlError>`.
The table below gives the success type. Blocks and slots start at zero.
Share one pool per directory and one `Arc<Heap>` per live relation.

## Startup and files

| Call | Success |
| --- | --- |
| `DataFiles::open(root: &str)` | DataFiles |
| `files.create(rel)`, `files.open_relation(rel)`, `files.drop_relation(rel)` | () |
| `files.extend(rel)`, `files.num_pages(rel)` | u32 |
| `files.read_page(rel, n)` | Box<Page> |
| `files.write_page(rel, n, &page)`, `files.sync(rel)` | () |
| `BufferPool::new(Arc<DataFiles>, frames: usize, Arc<dyn WalFlush>)` | BufferPool |
| `pool.pin_read(rel, n)`, `pool.pin_write(rel, n)` | ReadGuard, WriteGuard |
| `guard.page()`, `write_guard.page_mut()` | &Page, &mut Page |
| `pool.warm(rel, n)` | () |
| `pool.ahead()` | `Option<Ahead>`: the right to use one frame ahead of need |
| `pool.unlogged(rel, n)` | Option<Box<Page>> |
| `pool.flush_all()`, `pool.sync_files(&chosen)`, `pool.discard_relation(rel)` | () |

`rel` and `n` are u32. Opening creates missing directories and takes the
nonblocking exclusive lock on `krait.pid` until the last DataFiles owner drops.
Create opens a new `base/<rel>` without overwriting an existing file.
Extend reserves one block and returns its number. The file grows in 1 MiB
steps. Open recovers the logical end by skipping trailing all-zero blocks.
An unwritten reservation can disappear on restart. A written zero page has
a checksum, so it remains distinguishable from unused allocation.

Each open file has one handle for writes and syncs. The first read opens another,
and reads beside that one take up to 128 more that all files share, so a write
never waits for reads of the same file. At most 256 files have a handle for reading, and no more
than an eighth of the files that the process may have open (`ulimit -n`);
without one, or when the system gives no more, reads use the one for writes.

Use `pool.files()` for file management. Use direct page I/O only with the
cache offline. Under exclusive DDL access, retire the heap, call
`pool.discard_relation(rel)` to forget even dirty frames, then unlink via
`files.drop_relation(rel)`. The engine owns transactional DDL and file
creation/deletion durability.

## Pages that have left the pool

`pool.tend(room)` is for a thread of its own. From its first call on, a page
that leaves the pool goes to `kept.rs`, packed by `pack.rs`, as far as `room`
allows, and a miss looks there before it reads the file. Only one pool of the
same files may be tended.

**What is kept is what the file has.** Every write goes through
`DataFiles::writing`, which raises a number in `changes.rs` and takes the pages
out before the first byte is written, and lowers the count of writes that go on
after the last. Whoever keeps something that was read from the file, without the
page's frame, asks for the number before the read, and again with the store's
lock held. So forgetting a page is always right, and nothing has to be written
when the limit shrinks. Pages from the file have their checksum checked before
they are kept. Unpacking checks that the result is exactly one page.

Pages in memory have one of two forms. The quick one, `pack::quick`, is also
that of page images in the log, so it is durable. The dense one, `pack::dense`,
**is for memory only**: it has no version and must never get into a file. It
codes what the first one leaves with short codes for what is frequent, and takes
about 0.55 to 0.8 of its room for tables and 0.35 for an index of numbers, for
two to three times the time to pack and up to three times that to unpack, which
stays far below a read from any disk. `kept.rs` uses the quick form while the
data files seem to fit, that is while they have at most one and a half times the
limit and pages, without what writes left behind, haven't used up the room.
Otherwise it uses the dense one, and a page that still has the quick one is
packed again when it leaves the pool the next time.

With 256 of its pages in the store a file gets a `Model`, made from 16 of them,
and another one with 4096: two pages that stand before each page, as if they had
just been read, and codes for all. It is used only if it makes those samples a
sixteenth smaller, which it does where rows of different pages share words, and
not for indexes. A packed page says in its first byte which model it needs.
Models count towards the limit, take at most a 64th of it, about 42 kB each, and
go with the last page of their file. Pages that look random are found out in 3
to 4 µs and kept as they are.

Packed pages lie one after the other in segments of up to 1 MB, in regions of
33 MB that the allocator maps by themselves and returns whole. The limit counts
regions and the table of places. A full store empties its oldest
segment; pages that were asked for since they came are moved, the others are forgotten.
Pages of indexes (`page::of_index`) have segments of their own, and one of those has
its turn once while those of tables have eight.
From then on there is "room" again only when an eighth of the segments is empty.
Otherwise the few bytes that writes make free would be filled with long reads.

`loader.rs` fills free room in the background, with up to four threads, one for four processors, that
take pieces from one line, and `pace.rs` decides how many pieces may be on their
way. A miss in an index has all of that index loaded, before anything else, if it
isn't larger than half of the limit. A miss in a table has the 1 MB around it loaded.
Pieces of which seven eighths are here are left out.

`pace.rs` compares what a miss and a sync take with loading and without. The time
of a miss may grow by four fifths of what loading spares: a page that was loaded
counts once, when it is first asked for, as it would be here from then on
anyway. Until something is spared, 12 % is lent. If that doesn't come back in 48
stretches, the loader pauses.

`ahead.rs` reads and unpacks for `Heap::scan` with eight threads. Both show the
disk one reader that goes from front to back and announces the next pieces with
`fadvise`: that got the most out of a cloud disk. A scan sees a
page as the pool would show it: one that is in the pool, or that was written
since its bytes were read, comes from there. Scans keep pages
only while there is free room, so they push nobody out. Whoever waits for a
sync of the log holds `pool.waits().begin()` meanwhile.

## Heap and logging

`Heap::new(Arc<BufferPool>, rel)` is infallible. Open or create the file first.
`Tid` is `(u32, u16)`. Rows are opaque bytes, including any engine tuple header.

| Heap call | Success |
| --- | --- |
| `insert(&[u8], &mut append)` | (Tid, Vec<LoggedOp>) |
| `get(Tid)` | Option<Vec<u8>> |
| `update(Tid, &[u8], &mut append)` | (Tid, Vec<LoggedOp>) |
| `delete(Tid, &mut append)` | Vec<LoggedOp> |
| `scan(visit)` | () |

`visit: FnMut(Tid, &[u8]) -> Result<(), SqlError>` runs in TID order with no pin.
The engine supplies statement isolation. Heap writers serialize on the
relation's free-space hints ([free space](#free-space)). A growing row keeps its slot if packing
suffices. Otherwise update needs two frames and returns a replacement TID.
Deleted slots are immediately reusable. Missing updates/deletes give 02000.

Pass a closure matching `Append` to each mutation.

```rust
let (tid, records) = heap.insert(bytes, &mut |rel, block, op| {
    let mut payload = Vec::new();
    op.encode(&mut payload);
    // Engine adapter supplies the transaction and WAL envelope.
    append_record(rel, block, &payload)
})?;
```

1. The heap pins the affected pages and stages edits in private copies.
2. It calls `FnMut(u32, u32, &PageOp) -> Result<u64, SqlError>` once per
   WAL record in order. Return the nonzero, strictly increasing **end LSN**.
   Do not reenter the heap or pool in WAL callbacks.
3. Only after every append succeeds does it publish stamped pages and unpin.
   Each returned `LoggedOp { rel, page_no, op, lsn }` is a receipt.
   Never append these again. An error leaves the original tuples intact.
   A failed second append can leave a WAL prefix. The engine must abort
   the transaction and exclude or undo that prefix on recovery.
4. Implement `WalFlush: Send + Sync` with
   `flush_to(&self, lsn: u64) -> Result<(), SqlError>`. Eviction and checkpoint
   call it before each dirty write. Commit durability is the engine's job.

`heap.insert_run(rows, log)` stores many rows, none longer than a page
takes, page by page: vacant slots first, then new ones. It calls `log.filled`
once per page that existed, with the page, its former slot count, the vacant
slots it took and one FullImage, so a page of rows costs one record. New pages
go to `log.added` up to 512 at a time, which makes each with
`heap_page::filled`, logs its image and returns it. Their blocks are reserved together
(`files.extend_by`), and `pool.put_new` takes a finished page without reading
the file.

`heap.renew_run(page, rows, log)` gives many rows of one page new bytes, or takes
them out, and logs either one record for each or one image, whichever is
shorter. `heap.crowded` says before that which rows have to leave the page.

## Pages before the gate

One commit at a time changes pages, and all others wait behind it. So a
transaction first calls `Store::warm`, which loads the pages of the rows it
changed (`pool.warm`), and waits for the disk before it asks for its turn, not
during it. At most an eighth of the frames load pages at a time, and one
commit loads at most a sixteenth of them, so the installer always finds a
frame. A failure is ignored: the installer meets it again.

`warm` does the same for the leaves that get or lose single index entries. A
statement has read the leaf of a unique index, to look for the key, but not that
of another index. (A database that has an image in memory is much smaller than
the memory, so this is left out there.) `Btree::leaf_of` goes down to it without reading it, and
`pool.warm` then loads it. If an index is larger than memory and its keys come in
no order, nearly every entry needs a page from disk, and without this all other
commits would wait for each of them. If the tree changes before the turn comes,
the page may be the wrong one, and the installer loads the right one itself.

The first change of a page after a checkpoint has to log all 8 KB of it, and
the checksum of that takes longer than everything else that a short commit does
to the page. So `warm` also makes these records, up to 32 for one transaction:
`pool.unlogged` copies a page of rows if its next change will need that, and if
nobody uses it at the moment. The installer calls `Heap::edit` with an
`EditLog`, whose `image` appends such a record if the page's LSN is still the
one it was copied at, that is if nobody has changed the page since. Then the
change itself follows as a small record. Otherwise the record is thrown away. If
the page still has to be logged whole, that happens as described
[below](#checkpoints-and-recovery).

Mostly neither is needed. `pool.unready` picks the pages that need one of
them, as a rule without the lock on the pool: for every fourth frame there is a
hint of 16 bytes that names a page in memory and the LSN it was logged up to.
Pages share hints, so a page without one is looked up under the lock. If a hint is
wrong, the installer loads the page or logs it whole itself.

## Free space

Each `Heap` keeps the room of its pages in memory, as a tree of maxima: an
insert takes the last page used, else the last page of the file, else the
lowest page with enough room. Edits keep it current. Nothing is stored, so
after a restart it is learned again. In a file of up to 64 pages, an insert that
finds no room looks at them before it extends the file. In a larger one all
writers would wait for the disk behind it, so it extends the file and asks for a
survey in the background (`pool.wanted_survey`). Until that is through, the file
may grow though older pages have room. `heap.survey_run` reads the next 64 pages
past the pool and without a lock, and fills in only what no edit has noted, which
is newer than the file. A wrong hint costs a look: the insert checks the page. A
damaged page counts as full, and a read that fails ends the survey. The server
has one thread for this, which takes one file at a time and rests seven times as
long as it reads. VACUUM looks at all pages itself (`heap.survey`).

A new row takes the lowest slot without one, and what a page has room for
depends on all of its rows. While each slot of the page that got the last row
has one, the heap keeps their number and that room (`Tip`), so the next insert
needn't go over them. That holds as long as the page has the same LSN.

## Checkpoints and recovery

Set `pool.set_redo_lsn(checkpoint_lsn)` at startup and at checkpoint start
under the engine writer lock. The initial horizon is zero. When the old
page LSN is at or below it, the heap logs one FullImage of the finished
page in place of its deltas, or, with a record made
[beforehand](#pages-before-the-gate), the page as it was and then the deltas.
This includes first use of a zero block.
The image's own LSN and checksum are superseded by redo and write-out.

`pool.dirty_pages() -> Vec<((u32, u32), u64)>` reports the latest published
LSN of each dirty frame. Track the earliest required redo position separately.
`flush_all()` visits each frame once. Call it with no pins held, then
`pool.sync_files(chosen)`. It syncs every relation that was written since its last
sync, including pages evicted earlier, eight files at a time. A relation
opened at startup counts as written, since a killed server may have left
writes in the system's cache.
Concurrent edits can redirty a visited page. Dropping the pool does no I/O.

For offline redo, extend through the target block as needed. Decode exactly
one payload with `PageOp::decode(&[u8])`. Apply records in LSN order with
`storage::apply(&mut Page, &PageOp, lsn)`. It skips equal or older LSNs.
A checksum or layout failure on read gives XX001. So does a page that is newer
than the log was when the server started, unless this server has written it
since ([a log that lost its end](wal.md#a-log-that-lost-its-end)). For a torn page, start
from zeros and a covering FullImage, ignoring the damaged page's LSN.
Without a covering image, report corruption. Write the repaired page
through DataFiles. Raw write guards require the same WAL discipline.

## Layout and concurrency

`Page = [u8; 8192]`. See `page.rs` for header offsets. CRC32C covers all
bytes with the CRC field zero. Cache edits invalidate the stored CRC.
Each eight-byte heap pointer holds a little-endian u16 offset, length,
state (0 unused, 1 live, 2 dead) and reserved word. Tuples grow downward.
Compaction preserves live slots and packs in slot order.
PageOp tag 9 is a [packed image](wal.md#packed-page-images), which the store unpacks before `decode`.
PageOp tags 1 through 6 denote Init, Insert, Delete, Update, Compact and
FullImage. Init carries a type byte. Row edits carry a little-endian u16
slot and, except for Delete, a u16 length and bytes. Images are 8192 bytes.
Two more undo row edits and may be applied twice: 7 is Restore (slot u16,
former slot count u16, tuple or 65535 for none), 8 is Vacate (former slot
count u16, count u16, that many slots u16): it empties the slots that a run
of inserts took and removes the pointers it added.

rattleDB's 24-byte header and first pointer leave 8160 bytes. PostgreSQL 17
without TOAST has the same maximum for an entire tuple on 8 KiB pages.
Its [layout](https://www.postgresql.org/docs/17/storage-page-layout.html)
and [MaxHeapTupleSize](https://github.com/postgres/postgres/blob/REL_17_STABLE/src/include/access/htup_details.h#L655-L666)
give 8192 minus the 8-byte-aligned sum of 24 and 4. We match its
[54000 error](https://github.com/postgres/postgres/blob/REL_17_STABLE/src/backend/access/heap/hio.c#L491-L506)
`row is too big: size N, maximum size 8160`, rounding N up to eight bytes.
This is the limit of one tuple. A table row may be longer: the store splits it
into [several tuples](store.md). Only the system heap's rows meet the limit.

An edit is logged before the page changes, so a failed append leaves the page as
it was. A row that is deleted, replaced by one that isn't longer, or put where
there is room for it is then changed in the pinned page itself. Other edits
prepare a copy, which takes the page's place.

Both guard types pin exclusively. A mutable borrow marks a frame dirty.
A guard owns the frame's box until drop. CLOCK skips empty frame slots
whose boxes are checked out. A miss with no victim gives 53000. During
replacement, both page names point to the reserved frame so contenders
wait on a condition variable while I/O runs outside the table mutex.
Release pins before repinning the same page or calling flush_all.

A frame gets its memory with its first page and keeps it: a page that is read
or handed over is copied into it. The memory comes for 16 frames at first, then
for as many again as have some, up to 2,048 at a time. One by one, the frames
would lie between the rows of the load that fills them, and what the load frees
around them could not go back to the system.
