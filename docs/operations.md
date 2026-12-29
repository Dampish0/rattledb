# Running a server

What an operator needs in one place: starting and stopping, sizing memory,
routine maintenance, monitoring and upgrades. The linked guides have the details.

## Start

```sh
rattled --data /var/lib/rattledb --listen 0.0.0.0:5432 \
    --hba /etc/rattledb/hba.conf --users /etc/rattledb/users.conf \
    --tls-cert /etc/rattledb/server.pem --tls-key /etc/rattledb/server.key
```

The server creates a cluster in an empty or missing directory and recovers
an existing one; after a crash there is nothing to run by hand. It runs in
the foreground and logs to stderr, so let systemd, Docker or another
supervisor start it, keep its output and restart it. When it accepts
connections it prints `rattled: listening on ADDRESS:PORT`.

| Topic | Flags | Guide |
|---|---|---|
| Clients on the same machine | `--socket-dir` | [below](#unix-socket) |
| Who may connect | `--hba`, `--users`, `--authentication-timeout`, `--make-verifier` | [Authentication](auth.md) |
| Encryption | `--tls-cert`, `--tls-key`, `--ssl`, `--ssl-ciphers`, `--proxy-protocol-from` | [TLS](tls.md), [TLS proxy](tls-proxy.md) |
| Memory | `--buffers` | [below](#memory) |
| Checkpoints | `--checkpoint-distance` | [below](#checkpoints) |
| Memory for pages when the data is larger than it | `--packed-pages` | [below](#data-larger-than-memory) |
| Many clients that read by key | `--shared-reads` | [below](#shared-reads) |
| Archiving and recovery | `--wal-archive`, `--restore-from`, `--recovery-target` | [Backup](backup.md) |
| Standbys | `--standby-of`, `--slot`, `--replication-user`, `--sync-standbys`, `--max-slot-wal-keep` | [Replication](replication.md) |
| Two-phase commit | `--max-prepared-transactions` | [Settings](settings.md#prepared-transactions) |
| Time zones | `--timezone-dir` | [Dates and times](datetime.md) |

There is no `postgresql.conf`. Flags set what belongs to the server. For
defaults of sessions, use `ALTER DATABASE … SET` and `ALTER ROLE … SET`.

Use a local disk whose fsync is reliable, and one directory per server.

## Unix socket

`--socket-dir DIR` also listens on a Unix socket in the directory `DIR`, an
absolute path that has to exist. Without it there is none. Clients on the same
machine that use the socket need no port, and one client's short statements take
the server about a fifth less processor time.

```sh
rattled --data /var/lib/rattledb --listen 127.0.0.1:5432 --socket-dir /run/rattledb \
    --hba /etc/rattledb/hba.conf --users /etc/rattledb/users.conf
psql -h /run/rattledb -p 5432 -U alice shop
rdb -h /run/rattledb -p 5432 -U alice -d shop -c 'SELECT 1'
```

The files are those of PostgreSQL: `.s.PGSQL.5432`, which everybody may open,
and `.s.PGSQL.5432.lock` with the server's process. Both go when the server
stops. What a killed server has left is replaced at the next start, and a socket
whose server still runs is an error. To limit who can reach the server at all,
limit who can open the directory.

With `--hba`, only `local` records admit such connections, so without one
nobody gets in:

```text
# TYPE  DATABASE  USER   METHOD
local   shop      alice  scram-sha-256
local   all       all    peer
```

`peer` admits a system user under the same name, without a password
([methods](auth.md#access-rules)). The socket has no TLS, and needs none. In
`pg_stat_activity` such a session has no `client_addr` and the `client_port` -1.

## Signals

| Signal | Effect |
|---|---|
| SIGTERM, SIGINT | Let nobody in any more (57P03), end all sessions (57P01), which rolls back their open transactions, checkpoint, then exit with `rattled: clean shutdown`. That is PostgreSQL's fast shutdown; there is none that waits until clients leave |
| SIGHUP | Load the TLS certificate and key, the access rules and the users file again; established sessions stay as they are |
| SIGUSR1 | Promote a standby |

`SELECT pg_reload_conf()` does the same as SIGHUP and returns whether all
files were loaded. What can't be loaded keeps its previous contents, with
the reason in the log. A new name in the users file needs a restart.

Give the supervisor time for the checkpoint
before it kills the process (`docker stop --time 60`). A kill loses no
committed transaction, but the next start has more to recover.

## Checkpoints

The server makes a checkpoint for each 1 GB of its log. `--checkpoint-distance`
sets another amount in MB, from 16 to 1048576. A longer distance makes small
writing transactions faster. A shorter one makes the server ready sooner after
a crash and takes less disk: `wal/` holds up to about twice the distance, and
three times at most, besides what standbys and long transactions keep. After a
crash under a full load of small transactions, the server was ready after 5 to 7.5 seconds with 1 GB.
A clean stop leaves nothing to recover.

## Memory

| Pool | Default | Set with |
|---|---|---|
| Snapshot images: tables that readers use without waiting for writers | An eighth of the machine's memory or of the container's limit, at least 256 MB | `RATTLEDB_SNAPSHOT_BYTES`, in bytes |
| Scratch file for snapshot images that outgrow the first pool | Four times that pool, on disk, and an eighth of that for packed columns | `RATTLEDB_SNAPSHOT_SCRATCH_BYTES`, in bytes |
| Changes of open transactions | A second pool of the same size | the same variable |
| Buffer pool: pages read from disk | up to 128 MB, taken as pages are read | `--buffers`, in pages of 8 kB |
| Packed pages: those that have left the buffer pool | nothing until the data files outgrow half of the free memory, then up to three quarters of that | `--packed-pages`: `auto`, `off` or MB |

The first two are the ones that matter. **While a database fits in the
snapshot pool and its scratch file together, readers and writers don't wait
for each other.** It is fastest when the data in use fits in the pool; the
rest is read back from the file, which is in the data directory and takes
disk space only when it is needed. A database that has outgrown both is read
through the buffer pool. Readers and writers don't wait for each other there
either, but the row versions that open snapshots still need have [a quarter of
the snapshot pool](mvcc.md#snapshots-that-read-the-store), so a long REPEATABLE
READ transaction beside many writes can fail with `40001`. Changes of
definitions and very large transactions wait for all others that have written,
and hold them up until they end, [some of them readers
too](mvcc.md#snapshots-that-read-the-store). After a start, until somebody commits
while nobody else writes, [all take turns](mvcc.md#one-at-a-time): a transaction
that has written holds up all others until it ends, and so does `pg_dump`. Give the pool
more than the size of the data in use, and the file room for the rest, but no
more than the disk can spare: the tables and the log need room to grow. A row takes
80 to 100 bytes beside its values, and about 45 for each index with a short
key: a million rows of 100 bytes with an index on an `integer` take 240 MB.
Leave room beside the pool: after a bulk load or many scattered updates the
process can hold [much more than the pool counts](mvcc.md#budget-and-reclamation).

```sh
RATTLEDB_SNAPSHOT_BYTES=8589934592 RATTLEDB_SNAPSHOT_SCRATCH_BYTES=68719476736 \
  rattled --data /var/lib/rattledb --buffers 65536
```

The pools are caps, not reservations, and they don't cover everything:
sorting, hashing and results of running statements come on top. Together those
may take half of the machine, or of the container's limit; a statement that
needs more [fails with `53200`](query.md#memory) and the others go on.
`RATTLEDB_QUERY_MEMORY` sets another limit in bytes. See also
[MVCC](mvcc.md#budget-and-reclamation).

A connection that has been idle for 5 seconds gives back what its statements
only left behind for the next one. `tests/bench/connections.py` measures what
idle connections hold.

## Data larger than memory

Once the data files have more than half as many bytes as the machine has free
memory (or its container has, if that is less), the server keeps the pages
there that leave the buffer pool, packed: a page takes a tenth to nine tenths
of its size, by what is in it. It then needs the disk less often than with the
system's cache, which holds whole pages. `--packed-pages` takes:

- `auto`, the default: up to three quarters of what is free, together with what
  the pages take already, and never the last 256 MB. The server looks at
  `MemAvailable` and at the container's limit twice a second. When other
  programs take memory, it gives back the difference in the next half second.
- a number: so many MB, whatever is free. Set it where the server
  can't see how much it may use.
- `off`: nothing. The system's cache is all there is, as in earlier versions.

The limit covers all that the packed pages take. Beside it are up to 64 MB, and
at most a sixteenth of the limit, that the system holds for the threads that load, and 32 MB for each of the two scans
that may read ahead at a time.

While there is room, up to four threads, one for four processors, read what lies around the pages that
sessions miss: first all of an index of which a page was missed, then the tables,
in the order of the files. The loader compares what a page and a sync of the log
take with it and without. It begins with little, about an eighth of the time that
sessions wait for the disk. Then it takes four fifths of what it has spared them, so
sessions should be about as fast as without it, or faster, while memory fills. A
single read takes longer meanwhile, up to three times as long. If sessions
don't ask for what was loaded, it pauses.

Once memory is full, pages of tables leave long before those of indexes.

After a start this memory is empty, and it fills as pages are read.

Packing takes processor time, about 3 % in short transactions that change pages
which the buffer pool can't hold. If the processors are the limit and not the
disk although the data is larger than memory, compare with `off`.

## Shared reads

`--shared-reads cpu` saves processor time when many clients do nothing but read
one row by its key, again and again with the same prepared statement. A few
threads then read for all of them ([how](protocol.md#shared-reads)). In return the
usual read takes longer, and clients that wait for each answer before they send
the next read get fewer of them. So it is off by default, and worth it where
processor time costs more than that.

With 64 to 400 clients that do nothing else on eight processors, pgbench beside
the server and all data in memory, we measured these medians of nine rounds:

| Clients | Processor time per read, `off` / `cpu` | Reads per second | Median read | 99.9 % of reads within |
|---:|---:|---:|---:|---:|
| 64 | 9.2 / 4.9 µs | 206,000 / 171,000 | 0.18 / 0.26 ms | 1.1 / 1.1 ms |
| 96 | 8.4 / 4.7 µs | 219,000 / 183,000 | 0.23 / 0.33 ms | 1.4 / 1.5 ms |
| 128 | 8.8 / 5.1 µs | 223,000 / 189,000 | 0.29 / 0.40 ms | 1.9 / 1.8 ms |
| 200 | 9.4 / 7.1 µs | 221,000 / 200,000 | 0.45 / 0.55 ms | 3.1 / 2.8 ms |
| 400 | 10.2 / 7.6 µs | 209,000 / 201,000 | 0.92 / 1.03 ms | 6.5 / 5.5 ms |

It does nothing with fewer than about four busy clients for each processor. At
20,000 to 40,000 reads per second it cost about a sixth more processor time
instead of less.

## Maintenance

- **ANALYZE** runs by itself about once a minute for
  [tables that have changed a lot](statistics.md#automatic-analyze); writers
  don't wait for it. The planner uses its statistics to choose join orders and
  indexes, so run it by hand after loading data and before relying on them.
  `--autovacuum off` stops the automatic one.
- **VACUUM** is needed less than in PostgreSQL, because writers reuse the
  space of deleted rows by themselves. It finds the free room in every page
  after large deletes, and it never makes a file smaller. Writers wait until
  it has finished.
- **VACUUM FULL** gives the space back to the operating system. It writes the
  table and its indexes anew. Transactions that use the table wait, others
  only for the moment in which the new files are put in place.

There is no automatic VACUUM yet.

`--max-connections` (100 by default) limits [sessions](auth.md#connection-limit),
the last three of them kept for superusers. Each open session costs memory, so
put a connection pool in front of an application that needs hundreds.

Set `statement_timeout` and `idle_in_transaction_session_timeout` for
application roles, so that a forgotten transaction doesn't hold locks:

```sql
ALTER ROLE shop_app SET idle_in_transaction_session_timeout = '1min';
```

## Monitoring

| Question | Query |
|---|---|
| Who is doing what, and who waits for a lock? | `SELECT pid, usename, state, wait_event_type, query FROM pg_stat_activity` |
| Which statements cost the most? | `CREATE EXTENSION pg_stat_statements`, then [its view](statistics.md#pg_stat_statements) |
| Which tables need ANALYZE? | `SELECT relname, n_mod_since_analyze, last_analyze, last_autoanalyze FROM pg_stat_user_tables` |
| Does archiving work? | `SELECT * FROM pg_stat_archiver` |
| Are the standbys connected and current? | `SELECT * FROM pg_stat_replication` |
| Which slot holds back WAL? | `SELECT slot_name, active, restart_lsn, wal_status FROM pg_replication_slots` |
| How large is a database? | `SELECT pg_size_pretty(pg_database_size('shop'))` |

`pg_cancel_backend(pid)` stops a statement and `pg_terminate_backend(pid)`
a session ([details](backup.md#observe-sessions-and-intervene)). Counters
start at zero after a restart. Watch the free disk space: a failed archive
or an unused replication slot keeps WAL until it is fixed or dropped.

Transaction IDs are 64-bit and nothing needs freezing, so `datfrozenxid` and
`relfrozenxid` are NULL, and so is their `age()`. There is no wraparound to
watch for.

## Upgrades

1. Take a [base backup](backup.md#take-a-base-backup) and keep it. **There
   is no downgrade**: once a newer server has written to a directory, an
   older one may refuse it.
2. Stop the server with SIGTERM and wait for `clean shutdown`.
3. Replace the binary and start it on the same directory. It upgrades the
   formats it needs to by itself.

Run the same build on a primary and its standbys. To move from PostgreSQL,
load a plain `pg_dump` with `psql`, after checking what your application
uses against the [compatibility list](compat.md).

## When something is wrong

| Symptom | Look at |
|---|---|
| `cannot open DIR` at start | The rest of the line. `database files are incompatible with server`, `invalid control file magic or version` and `wrong control file length` mean that a newer build has written the directory, or that the file is damaged. The first one [names the feature](wal.md#needed-features) that this build lacks |
| Reads have become slow while others write | The database has outgrown the [snapshot pool and its scratch file](#memory) |
| Statements hang | `wait_event_type = 'Lock'` in `pg_stat_activity`, and sessions `idle in transaction` |
| `40001` or `40P01` errors | Expected under REPEATABLE READ, SERIALIZABLE or with deadlocks: run the transaction again |
| `XX001` with "The page was changed at … but the write-ahead log ended at …", and a line about a lost end in the server's log | The end of `wal/` is gone or damaged: a file was removed, or the disk lost what it had confirmed. Commits are missing, and the data files can contradict each other. Restore a backup, and look at the disk ([details](wal.md#a-log-that-lost-its-end)) |
| The disk fills with WAL | `pg_stat_archiver`, replication slots |

Report anything else in the [issue tracker](https://github.com/Dampish0/rattledb/issues),
and security problems as described in [SECURITY.md](../SECURITY.md).
