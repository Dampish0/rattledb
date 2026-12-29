# Replication protocol and replay

How a primary sends its log, how a standby installs it, and what an online
backup looks like on the wire. Running a pair of servers is described in
[physical replication and failover](replication.md).

## Protocol and replay

Startup accepts `replication=true` or `database`. Use simple queries
`IDENTIFY_SYSTEM`, `TIMELINE_HISTORY n`, `CREATE_REPLICATION_SLOT name PHYSICAL`,
`DROP_REPLICATION_SLOT name`, `BASE_BACKUP` or
`START_REPLICATION [SLOT name] [PHYSICAL] X/Y [TIMELINE n]`.
History rows expose a filename and bytea text with parent, fork LSN and
branch ID per line. A prefix request streams continuously through forks.
There is no cascading replication or PostgreSQL WAL interoperability.

The primary publishes durable ends only between transactions. A sender
that has been idle for 250 ms also publishes what no commit followed, such
as a sequence change. XLogData
uses CopyBoth and standard big-endian w headers with start, sampled end
and send time. Each chunk carries up to 64 KiB of [rattleDB WAL](wal.md).
The sampled end stays fixed for a range. Send an r status per chunk and
on requested k keepalives. The sender accepts h feedback but has no MVCC
horizon to adjust. It has up to 32 chunks under way,
one at first and one more with each answer, so a round trip of some
milliseconds doesn't hold it up. An incomplete range stays in memory and is
asked for again on reconnect. Past 64 MiB, which only a long transaction needs,
it goes to an unnamed file in the data directory. A backlog goes out in ranges
of about 16 MB, or one transaction if that is longer.
A standby that is behind receives the next range while it installs one: if a
range of that size came at once after another, a thread installs it. What
arrives meanwhile is installed as one range, up to 48 MB. They are
still installed one by one, in order. Its feedback then names the last range
that is installed, so the primary hears of the newest one with a later status.
Budget scratch space for the log of the two longest transactions.

A complete range takes the same exclusive reservation as a SQL batch.
Every record is checked as it arrives. Then two threads work at once: one
appends the range to the log, forces it and persists the receive end; the other
repeats it in the buffer pool. The pool writes no page before the receive end
covers its last change, and the range is acknowledged when both are done.
Restart truncates any suffix behind the receive end and runs normal recovery
from the last restart point. Incremental and startup replay share
the WAL redo loop and the store Restart handler, including compensation,
allocation, heap and B+tree records, and changes pages with
several threads as [recovery](wal.md#recovery) does. Primary restart finishes deferred
index inverses and logs their physical changes before publishing. The
standby never generates its own checkpoint or compensation WAL.
A checkpoint that the primary took while a transaction was open, as
`CHECKPOINT` in a transaction block does, is no restart point for the standby.
It keeps the one before, and the log since then.

Changed pages stay in the pool. At a checkpoint of the primary that can be a
restart point they are written and synced, and then local control moves there.
While the standby is behind, it does so only after three checkpoint distances
of log, so `wal/` can take that much more meanwhile.

## Online backup format

A quiescent checkpoint forces the data files and sets the full-image
horizon. Open descriptors and original lengths survive concurrent DROP.
Copying runs outside the reservation. Sample the stop position under the
reservation after the last file read. First-change images repair torn
pages, page LSNs skip newer images and allocation records create new
relations. Recovery repeats WAL through the stop position.

BASE_BACKUP returns CopyOut with these CopyData bodies, in order.
Header integers are big-endian. File and WAL bytes are unchanged.

* B, checkpoint/start u64, system ID u64, UTF-8 timeline history.
* For every relation, f, OID u32, length u64, followed by that many
  bytes in raw frames of at most 64 KiB.
* e, stop u64, last commit time at stop u64 (microseconds since 2000,
  all ones if unknown; clients also accept the older 8-byte trailer), the
  needed [features](wal.md#needed-features) u64 only if there are any (a client
  before 0.7.0 refuses that), then w frames covering [start, stop), then CopyDone,
  CommandComplete and ReadyForQuery.

The client derives filenames locally, checks WAL framing, syncs data and
directories and publishes `krait.control` last. This is a rattleDB backup
format. PostgreSQL tar tools cannot restore this custom stream. A BASE_BACKUP
request with PostgreSQL 17 options uses the separate tar protocol instead.
