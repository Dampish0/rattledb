# Settings

rattleDB knows the parameters of PostgreSQL 17 that a session can set, and
the server parameters that describe it. `SET`, `SET LOCAL`, `RESET`, `SHOW`,
`set_config`, `current_setting`, `ALTER ROLE ... SET`, `ALTER DATABASE ... SET`
and the startup packet all go through the same checks. `pg_settings` lists
them with PostgreSQL's units, ranges, defaults and descriptions.

```sql
SET work_mem = '64MB';                      -- units as in PostgreSQL
SET LOCAL statement_timeout = '5s';         -- until the transaction ends
SELECT set_config('app.user_id', '7', true); -- custom settings have a dot
```

Limits of the whole server are environment variables, such as
[`RATTLEDB_QUERY_MEMORY`](query.md#memory) for the memory of statements.

## What a setting does

A setting is one of four kinds, given by `effect` in
[`crates/syscat/src/settings.rs`](../crates/syscat/src/settings.rs):

| Kind | Meaning | Examples |
|---|---|---|
| Used | Changes how the server behaves | `search_path`, `DateStyle`, `TimeZone`, `statement_timeout`, `row_security` |
| Free | Tunes PostgreSQL's planner, memory or debugging. Valid values are stored and shown, and change nothing | `work_mem`, `enable_hashjoin`, `random_page_cost`, `jit` |
| Fixed | Only the value that describes rattleDB is accepted. Others give `0A000`, so no session relies on a behavior it doesn't get | `temp_tablespaces` |
| Server | Describes the server and can't be set by a session (`55P02`) | `max_connections`, `server_version`, `wal_level` |

With `standard_conforming_strings = off` the server rewrites a plain
literal that holds a backslash as `E'...'` when the text arrives, so views and
functions mean the same under either setting. The positions of later errors in
that text then count the added characters. Bodies between `$$` keep standard
strings.

An unknown name gives `42704`, and a value of the wrong type or outside its
range gives `22023`, both with PostgreSQL's message and hint.
`synchronous_commit = remote_apply` gives `0A000`.

### `wal_compression`

Off by default. `on` or `pglz` [packs the page images](wal.md#packed-page-images) in the log,
which makes the log shorter. With 400,000 rows of 90 bytes, a third of them
random, an `UPDATE` of one row in 100 after a checkpoint logged 5.0 kB per row
instead of 8.4, one of every tenth row 0.8 kB instead of 1.2, one of all rows 63 bytes
instead of 108, and an `INSERT ... SELECT` 84 instead of 136. That is less to
write, to send to standbys and to keep in an archive, but one processor packs
about 45,000 pages per second: with the log in memory, the first two took 121 ms
instead of 54 and 190 instead of 109. So it pays where the disk or the network is slow.

Only a superuser can set it, for a session, a role or a database, as in
PostgreSQL. Both values mean rattleDB's own form, and `SHOW` says `pglz` for
both. `lz4` and `zstd` give `22023`. It counts from the next transaction on; for the
one that is open it may or may not. Work that belongs to no session, such as the
background vacuum, leaves its images as they are.

Once a transaction has written with it on, 0.6.0 and older can't open the
data directory any more, also after it is off again, and a standby of such a
build stops there. Upgrade the standbys first ([needed features](wal.md#needed-features)).

## Server settings

| Setting | Value | Set by |
|---|---|---|
| `max_connections` | 100 | `--max-connections N` ([limit](auth.md#connection-limit)) |
| `superuser_reserved_connections` | 3 | Fixed |
| `autovacuum` | on | `--autovacuum on\|off` ([automatic ANALYZE](statistics.md#automatic-analyze)) |
| `autovacuum_naptime` | 1min | Fixed |
| `autovacuum_analyze_threshold` | 50 | Fixed; a table's storage parameter comes first |
| `autovacuum_analyze_scale_factor` | 0.1 | Fixed; a table's storage parameter comes first |

## Output styles

`DateStyle` (ISO, SQL, Postgres and German, with DMY, MDY or YMD),
`IntervalStyle` (all four), `bytea_output` and `extra_float_digits` apply to
results, to casts to text and to values inside arrays, records and ranges.
DateStyle's field order also decides how `01/02/2024` is read.

Stored expressions don't change with the session. A date, time or interval
literal in a default, check, generated column, index, view or policy is read
once, when the object is created, and stored in a form no setting affects.

## Timeouts

| Setting | Limits | Error |
|---|---|---|
| `statement_timeout` | One statement | `57014`, and the session goes on |
| `lock_timeout` | One wait for a lock | `55P03`, and the session goes on |
| `idle_in_transaction_session_timeout` | Waiting for the client inside a transaction | FATAL `25P03` |
| `idle_session_timeout` | Waiting for the client outside a transaction | FATAL `57P05` |
| `transaction_timeout` | A whole transaction, busy or idle | FATAL `25P04` |

Zero, the default, means no limit. A `COPY FROM STDIN` waiting for data is
not interrupted by the last three, as in PostgreSQL.
[`tests/clients/timeouts.py`](../tests/clients/timeouts.py) runs against
either server.

## Prepared transactions

`max_prepared_transactions` is read at startup, from
`--max-prepared-transactions N`, and is 0 by default, which disables
[`PREPARE TRANSACTION`](mvcc.md#two-phase-commit). Transactions prepared
under a larger value stay, and can be finished, after it is lowered.

## Differences

- A prepared statement reads its date and time literals again at each
  `EXECUTE`, so a `DateStyle` changed after `PREPARE` applies to them.
- Defaults of function arguments and `WHEN` conditions of triggers are not
  fixed at creation. Write their dates in ISO form.
- `EXPLAIN` and the row values in constraint errors always use ISO dates.
- `SET client_encoding` accepts `UTF8`, `SQL_ASCII` and the encodings with
  one byte for a character; others give `0A000` ([protocol](protocol.md#client-encoding)).
- `check_function_bodies` has no effect. `CREATE FUNCTION` checks only the
  body's own syntax, and other errors appear when the function runs.
- `extra_float_digits` set by `set_config` in a `SELECT` list applies from the
  next statement, not to the same row.

## Collations

The server compares bytes, as PostgreSQL does under `C`. It accepts the
collations that sort that way and keeps their names: `default`, `C`,
`POSIX`, `ucs_basic`, `pg_c_utf8` and `C.utf8`, in expressions, columns,
`ALTER COLUMN TYPE`, domains, index keys, `ORDER BY` and partition keys.
`pg_collation`, `attcollation`, `indcollation`, `typcollation`,
`pg_get_indexdef`, `information_schema` and `collation for (x)` report them,
with the schema where the search path finds another collation of that name
first. `pg_collation_is_visible` answers the same question.
A column of a view, a materialized view or `CREATE TABLE AS` gets the
collation of its expression, as PostgreSQL derives it.

`CREATE COLLATION` takes `FROM` another one, `locale`, or `lc_collate` and
`lc_ctype`, naming `C`, `POSIX` or `C.UTF-8`, with provider `libc` or
`builtin`. `DROP`, `ALTER ... RENAME`, `OWNER TO`, `SET SCHEMA`,
`REFRESH VERSION` and `COMMENT ON COLLATION` work on the collations made.
A collation is catalog record tag 151.

Any other collation does not exist (`42704`), and creating one that would
sort differently (`en_US`, ICU, nondeterministic) is `0A000`: no name is
accepted and then sorted wrongly. Two different explicit collations in one
comparison or concatenation give `42P21`.

Differences:

- `ILIKE` and `lower` fold ASCII letters only, also under `pg_c_utf8`.
- A partition key's `COLLATE` is accepted and not printed back.
- Conflicting explicit collations are found in operators, not between the
  arguments of a function or the branches of `CASE` or `UNION`, and
  conflicting implicit ones (`42P22`) are not found at all.
