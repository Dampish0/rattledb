# Wire protocol

Startup, authentication and parameter status are described in [auth.md](auth.md).
After startup, a session handles simple Query and the extended protocol on
the same TCP connection. Messages larger than 1 GiB and unknown tags cause
a fatal 08P01. Errors in an extended operation discard messages up to Sync.
Flush writes pending replies without ending the transaction.

## Statements and portals

Parse accepts at most one SQL statement. The binder resolves parameters
from Parse OIDs, casts, operators and assignment targets. A bare output
parameter becomes text. An unresolved slot such as the argument of
`$1 IS NULL` gives 42P18. Describe uses the bound metadata, so describing
a write or `SELECT 1 / 0` has no execution side effects. Bind converts
each parameter to an engine value. The original SQL is never interpolated.

SQL PREPARE, EXECUTE and DEALLOCATE share the named statement map with
protocol clients. Named statements live until Close, DEALLOCATE or
disconnect. A new unnamed Parse or simple Query drops the unnamed
statement. Bind replaces the unnamed portal. A portal retains its statement
even after Close on the statement. A positive Execute row limit suspends
a portal when that many rows have been delivered, including an exact
multiple. A later Execute completes with the number delivered in that call.
A finished portal without result columns can't run again (55000).

The first Execute materializes the engine result. Suspension limits delivery,
so a large query can still use memory proportional to its entire result.
Describe, Bind and Execute answer by the transaction's current catalog. A
dropped relation can give 42P01. A change in column count, type or type
modifier gives 0A000 (cached plan must not change result type). SQL EXECUTE
checks the same result contract. Transaction control prepared over the wire
must be run through Bind and Execute.

A prepared SELECT, INSERT, UPDATE or DELETE keeps its result columns and its
plan for the next execution, by the protocol or by SQL EXECUTE. Both are made
anew when the version of the database's or the cluster's catalog, a setting,
the user or the role is another one than before, when the transaction has
definitions of its own, and in a session with temporary tables. A plan with a
value for one statement only, such as `now()` in a comparison, isn't kept.
Access paths and the order of joins are chosen at each execution, with the
parameter values, so there is no generic plan that suits some values badly.

A prepared SELECT that reads one row of one table by the whole of a primary key
or unique index, as `SELECT name FROM t WHERE id = $1` does, is answered from
its second execution on without a transaction being set up for it
(`crates/rattled/src/protocol/keyed.rs`): with one look into the newest committed
snapshot. That is so in READ COMMITTED and outside a transaction block, when
Bind, Describe if there is one, Execute without a row limit and Sync, or the
Bind of the next execution, arrive together, as most drivers send them. The key has to be compared with parameters
or constants, whole numbers, `text`, `varchar` or `uuid`, and the result has to
consist of columns of the table. It isn't so for a view or a partitioned table,
under a row-level security policy, with `pg_stat_statements` in use, in a
session with temporary tables, with a `transaction_timeout`, for a parameter
that is NULL or not valid, or while another session has or wants a lock that
keeps readers out of the table: the statement then runs as usual, with the same
result, error or wait. Such a read never waits, so it doesn't look at
`statement_timeout`. It counts in `pg_stat_user_tables`, `pg_stat_activity` and
`pg_prepared_statements` like every other. As long as a session does nothing
but such reads, the counters of the tables get them once a second, and at the
latest after it has been idle for five seconds.

A client that sends many of these reads at a time, as `pgbench` does with
`\startpipeline` and drivers do in pipeline or batch mode, gets their answers
at a time as well: one system call takes up to 8 KB of messages, and one sends
all the answers. Up to 64 reads of one statement also look for their rows
together, step by step, so that the processor fetches the parts of the index
and the table that they need at the same time (`Pages::spots` in
`crates/store/src/leaves.rs`). It doesn't matter whether each read has its own
Sync or all share one, and simple queries sent in one piece gain in the same
way. What comes between them, or fails, is handled as usual, in order.

A simple Query that a session has sent before with other constants runs the
same way from its second time on (`crates/rattled/src/repeated.rs`): neither
parsed nor planned, with its constants as parameters. That is so for a SELECT
of one table or view, up to 960 bytes long, without a locking clause, whose
constants are whole numbers without a sign, or strings, that `=`, `<>`, `<`,
`<=`, `>` or `>=` compares with a column in WHERE. It is also so for an `UPDATE`
or `DELETE` that names no other table, and for an `INSERT` of one row of `VALUES`
without `ON CONFLICT`. Their constants can also be what a column is set to, and
whole numbers that are added to a column or taken from it (`SET n = n + 5`), and
the whole numbers can have a sign. A string has to be a `text`, `varchar` or
`uuid`. Constants in other places are part of the text, and have to be the
same. A query with a comment, an `E''` or `$$` string, a cast of
such a constant or a name that begins with `pg_` always runs as usual, and so
does each one while the session has temporary tables. A session keeps up to
128 of them, until it has been idle for five seconds. Views and messages show
the text as it was sent, and errors point into it.

## Error and notice fields

Besides severity, SQLSTATE, message, detail, hint, position and context, an
error carries the object that it is about, as PostgreSQL does: `s` schema, `t`
table, `c` column, `d` data type and `n` constraint, each only when known.
Constraint violations (23502, 23503, 23505, 23514, 23P01) and errors of rows
that a new constraint does not fit have them; so does RAISE with the matching
USING options.

`pg_prepared_statements` lists the session's named statements, from PREPARE
and from Parse. Every execution plans anew: `custom_plans` counts executions
of a statement with parameters and `generic_plans` those of one without.

A parameter compared with a column of `oid`, `name` or a `reg*` type is
described as that type (`= ANY($1)` as its array).

## Cursors and portals

SQL cursors (see [queries](query.md#cursors)) and protocol portals share one
namespace. Describe, Execute and Close Portal work on a SQL cursor by name,
which is how psycopg3's `ServerCursor` reads one: Describe returns its columns
in text format, Execute reads forward up to the row limit and Close closes it.
Bind to the name of an open cursor, and DECLARE with the name of an open
portal, give 42P03. `FETCH` itself can be prepared and bound like a query, and
Bind chooses text or binary results. A simple-query `FETCH` from a `DECLARE
BINARY` cursor returns binary rows.

## Session reset

A pooler hands a session to its next client with `DISCARD ALL`. It returns
the session to the login role (ending SET SESSION AUTHORIZATION and SET
ROLE), does RESET ALL, drops every named prepared statement and portal and
every temporary relation, closes every cursor, and forgets `currval`, `lastval` and cached
sequence values. It does `UNLISTEN *` and releases the session's
[advisory locks](mvcc.md#advisory-locks). Permanent definitions that use a temporary sequence are
dropped with it (see [sequences](dml.md#sequences)). It commits at once. It is refused
with 25001 in a transaction block, a query of several statements, a
function, and after another Execute in the same pipeline.

`DISCARD SEQUENCES` and `DISCARD TEMP` (or `TEMPORARY`) do their part of
that and are allowed in a transaction block. A rollback restores dropped
temporary relations but not sequence values. No ownership check applies.
`DISCARD PLANS` is accepted and does nothing, as there are no cached
generic plans. A DISCARD from a session without temporary relations does
not wait for the writer lock.

## Notifications

`LISTEN name`, `UNLISTEN name | *`, `NOTIFY name [, 'payload']`,
`pg_notify(channel, payload)` and `pg_listening_channels()` follow PostgreSQL
17. All are transactional: LISTEN and UNLISTEN take effect at commit, and a
notification is delivered only if its transaction commits, after the data is
visible and in commit order. ROLLBACK and ROLLBACK TO drop what they undo.
The same channel and payload twice in one transaction is delivered once.
Channels belong to a database. A channel name is shorter than 64 bytes and a
payload shorter than 8000. On a standby LISTEN and NOTIFY give 25006.
Nothing is written to disk and nothing is replicated.

Delivery is a `NotificationResponse` carrying the sender's process ID, the
channel and the payload. An idle session is sent it at once,
without asking: a second small thread watches its socket meanwhile, so that
neither has to wake up without a reason (`crates/rattled/src/lookout.rs`). A session in a transaction block is sent it when the block
ends, before ReadyForQuery. A session that listens to a channel also gets its
own notifications.

At most 16 MB may wait for one session, and each notification counts its two
strings and 64 bytes. A session that goes over is ended with FATAL 54000, so
one that doesn't read can't slow the others or grow memory without bound. A
session whose client takes no bytes for 30 s while notifications are written
to it is closed. One transaction may raise 64 MB of notifications.

## Transactions

`COMMIT` or `ROLLBACK AND CHAIN` (also `END` and `ABORT`) starts a new block
with the old one's isolation level, read-only and deferrable flags. In a failed
block it rolls back and chains. Outside a block, including in an implicit batch
of several statements or a pipeline, it gives 25P01. `CHECKPOINT` (superuser
or `pg_checkpoint`) runs the store's fuzzy checkpoint, as the server does by
itself when the log has grown.

A simple Query or an extended series through Sync is one implicit batch.
BEGIN extends the batch across Sync and Query boundaries. ReadyForQuery
reports I outside a transaction, T in a transaction and E after a failure.
COMMIT in E rolls back. `VACUUM`, `CREATE DATABASE`, `CREATE INDEX CONCURRENTLY`
and others that commit by themselves give 25001 after another Execute of the
series. Portals close at transaction end. On disconnect
the session rolls back any open batch. If a definition was given one of its
temporary sequences, it then runs `DISCARD ALL` to drop that definition
durably.

Metadata-only Parse, Describe and Bind can use a snapshot of committed
definitions without reserving the single writer. Recovery initializes
that snapshot and only a successful DDL commit publishes a replacement.
Once execution acquires the store transaction, the session sees its own
DDL. Other sessions can still prepare against the committed schema.

The session retains its [transaction locks](locks.md) through Sync or
transaction end. Other executions can wait behind an idle holder.
An unrecoverable statement error aborts the transaction and releases
its locks even in E. A suspended portal retains materialized values
without page pins or latches. Flush can expose provisional CommandComplete
messages. For an implicit extended batch, wait for CommandComplete and
ReadyForQuery after Sync with no intervening error before recording an ACK.
The final simple-query tag and explicit COMMIT wait for durable commit.

## Data formats

Format zero uses UTF-8. Format one uses network byte order for integers,
OIDs and IEEE floats, a byte for bool, UTF-8 for string types, and
base-10000 digits with weight, sign and scale for numeric results.
The engine lacks native int2, float4, name and oid columns. These wire
parameters use wider values internally and retain their OIDs and binary
widths for direct projection. Operations on them use the engine types.
Numeric parameter binary input is outside the results-only numeric scope.
Values of a database's own enums, composite types, domains and ranges, and
arrays of them, are read in binary by their definition
(`crates/engine/src/own_binary.rs`). As in PostgreSQL, the OID that is sent with
an element or field is compared only between built-in types.

COPY accepts table columns in both directions, or a query for COPY TO. All
options of PostgreSQL 17 work, in parentheses and in the older syntax:
HEADER (also MATCH), DELIMITER, NULL, DEFAULT, ENCODING, ON_ERROR,
LOG_VERBOSITY, and QUOTE, ESCAPE and the three FORCE options for CSV. FREEZE
does nothing, because the store keeps no age of a row. `COPY FROM ... WHERE`
drops the rows that don't match before they reach a trigger. COPY FROM
assembles one logical record at a time across CopyData boundaries and
inserts into the session's heap transaction under one statement mark.
CopyFail, bad fields, constraints and disconnect roll back the load. COPY TO
reads through the same transaction and emits one CopyData per record. It
materializes a query first. The rows of a stored table are sent while they are
read, so they don't have to fit into memory: the table is cut into parts of 16
leaves of the snapshot, the next few parts are read and written in the
format of the COPY by up to `max_parallel_workers_per_gather` threads, and
the session sends them in order. An error in a row comes after the rows before
it, as in PostgreSQL. A table with a row security policy for the user, with
children, or with a column of another type than the numbers, strings, `bytea`,
`json`, `jsonb`, `boolean`, `uuid`, dates and times is copied as a query.

As in PostgreSQL, COPY FROM adds up to 1,000 rows or 64 kB of text at a time,
so a bad value in a later row is reported before a duplicate key in an earlier
one of the same batch. The threads that `max_parallel_workers_per_gather`
allows split the next few batches into fields, parse the values and encode rows and
keys ahead of the session (`engine/src/ahead.rs`). After the first 1,000 rows, the
session checks and adds batches with up to 4 MiB of text together, so that it
writes full pages and reads each leaf of a unique index once for all of their
keys. If anything about a batch is out of the ordinary, such as a bad value, the
session adds those before it and does that batch itself, row by row. If a key
exists, it does so for each batch that it took together. So errors, their lines
and the triggers' order stay the same.
A BEFORE ROW or INSTEAD OF trigger, a partitioned
table, or a volatile default or WHERE makes it go row by row; `nextval` does
not. A simple SQL function in the WHERE counts as what its body does.

### Server files

`COPY t FROM '/path'` and `COPY t TO '/path'` read and write files on the
server's machine, with the rights of the operating system user that runs
`rattled`. They need superuser rights or membership in
`pg_read_server_files` or `pg_write_server_files`. The name for COPY TO must
be absolute; for COPY FROM, a relative name starts at the data directory.
COPY TO replaces an existing file once the query has run, and an error while
it writes leaves the file incomplete. Errors carry PostgreSQL's SQLSTATEs
(58P01 for a missing file, 42501 without the right). `COPY ... PROGRAM` is
refused with 0A000: rattled never starts other programs. COPY isn't
available inside functions.

`pg_read_file`, `pg_read_binary_file`, `pg_ls_dir` and `pg_stat_file` read and
list files the same way, with PostgreSQL's arguments, results and errors. Only
superusers may call them. Members of `pg_monitor` may also call
`pg_ls_waldir()`, `pg_ls_logdir()`, `pg_ls_tmpdir()`,
`pg_ls_archive_statusdir()`, `pg_ls_logicalsnapdir()`,
`pg_ls_logicalmapdir()`, `pg_ls_replslotdir(slot)` and
`pg_current_logfile()`. The log goes to standard error and never to a file of
the server's, so `pg_current_logfile()` is NULL and `pg_rotate_logfile()`
gives false with a warning. The data directory has rattled's own layout: it
has no `PG_VERSION`, the write-ahead log is in `wal`, and
the folders of the archiver and of logical decoding are always empty.

ON_ERROR ignore skips a row when a type refuses one of its values or a
domain's constraint does, and ends with a notice of how many. Any other
error, such as a missing column or a duplicate key, still ends the COPY.

`COPY ... BINARY`, `WITH BINARY` and `(FORMAT binary)` use PostgreSQL's
binary file layout in both directions: the signature, flags and header
extension, then per row its field count and each field after its length, and
a count of -1 at the end. A field has the binary form that a parameter or a
result of its type has. A malformed file is `22P04` with the line and column,
and is reported before any row is written.

## Client encoding

The server stores and works in UTF8. `client_encoding` is set at startup, by
`SET`, `SET NAMES` or `set_config`, with PostgreSQL's spellings:

- `UTF8` and `SQL_ASCII`, which convert nothing; input must be UTF8.
- The encodings with one byte for a character: `LATIN1` to `LATIN10`,
  `ISO_8859_5` to `ISO_8859_8`, `WIN1250` to `WIN1258`, `WIN866`, `WIN874`,
  `KOI8R` and `KOI8U`. `psql` on Windows asks for the one of its console.

With one of the second kind the session converts at the protocol border: query
text, statement and portal names, text and binary parameters, `COPY` data both
ways, column names, row values, notices, errors and notification payloads.
A character that the encoding lacks gives `22P05` in place of the message
that holds it (rows sent before it stand); in a notification it closes the
connection. A byte without a character in what the client sends is `22P05`.
A binary `xml` value is read in the encoding that its declaration names, or
UTF8, whatever `client_encoding` is, and is sent declared as the client's.

`convert`, `convert_from`, `convert_to`, `length(bytea, name)` and `COPY`'s
`ENCODING` accept the same encodings. Between two of them `convert` has the
14 direct pairs that PostgreSQL has, and gives `42883` for others.
`crates/builtins/src/encoding/pages.rs` holds the tables, recorded from
PostgreSQL 17.

Differences from PostgreSQL:

- The encodings with several bytes for a character (`EUC_JP`, `SJIS`, `BIG5`,
  `GBK`, `GB18030`, `UHC` and others) are `0A000`; at login `22023`.
- Not converted: the startup packet's user, database and application name,
  the parameter values reported at startup, fatal errors at login, and the
  fast-path function call's arguments and result.
- A non-ASCII `application_name` is not escaped as `\x..`.

## Cancellation

BackendKeyData contains a session ID and four bytes from /dev/urandom.
A separate registry lets CancelRequest signal the executing session while
it holds the engine lock. Requests get no reply. A matching request sets
an atomic flag checked during heap decoding, row processing, writes and
at sort completion. Queued requests check cancellation, disconnect and
statement_timeout between timed waits. Every message of the extended protocol
has the whole time of statement_timeout. lock_timeout limits each logical
lock acquisition. Blocking socket I/O can delay cancellation.

After ReadyForQuery the session waits for the next message no longer than
its [idle and transaction timeouts](settings.md#timeouts) allow, then sends a
FATAL error and closes. It first looks for the message for up to 50
microseconds without sleeping, since many clients answer sooner than a
sleeping thread is back (`Stream::glimpse` in `crates/tls`). At most a quarter
of the processors do so at a time, other threads go first, and a session whose
client takes longer soon tries it only once in a thousand statements. While
more than about four clients for each processor keep sending, none does.

## Shared reads

To sleep until a client's next message and to wake up again takes the system
several times as long as a read of one row by its key takes the server. With
`--shared-reads cpu` a few threads therefore read for many clients. That saves
processor time, but the usual read waits longer, so it is off by default
([what it costs and saves](operations.md#shared-reads)).

It begins when more than about four clients for each processor keep sending
(`crowded` in `crates/tls`), and so fast that all of them together would send
6 reads in a millisecond for each processor. Then a session whose client does
nothing but execute one prepared read of one row by a whole number, one after
the other, lends its connection to a reader
(`crates/rattled/src/protocol/rounds.rs`). A reader is a thread that
goes round the connections it has, takes what has arrived from eight of them
without waiting, looks for the rows of these clients together, answers each, and
goes on to the next eight. The session's own thread sleeps meanwhile.

A reader does nothing but that. The session has its connection back, with every
byte that it still has to answer, as soon as

- anything else arrives than the next execution of that statement,
- the client leaves, or doesn't take its answer at once,
- a definition, a right or a setting has changed, or the table is locked,
- someone ends or cancels the session,
- the client is silent for 50 ms, or a second has passed, after which the session
  counts its reads for the [statistics](statistics.md).

It also has it back once fewer than two clients for each processor are left on
readers for 0.2 s, or all of them send fewer than 3 reads in a millisecond for
each processor, since then its own thread answers sooner for not much more.

`--shared-reads eager` is for tests: with it, it doesn't matter how fast they send.

A reader that finds nothing at all in a round sleeps for about 30 µs. To wake up
in time it sets its own `timerslack_ns` in `/proc`; where it can't, it sleeps for
about 70 µs.

A session with TLS, an `idle_session_timeout`, a transaction, notifications or
temporary tables keeps its thread. So does one that reads a table with row
security, whose plan holds for its own role only. Reads are looked up together
if they are of the same table and key in the same database. The statement was
planned, and the right to read the table checked, by each session itself.

See [client checks](../tests/clients/README.md) for reproduction commands.
