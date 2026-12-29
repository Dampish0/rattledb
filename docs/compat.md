# PostgreSQL 17 compatibility

Durable rattleDB matches **3,911 of 3,919** PostgreSQL 17.11 statements in the
sequential corpus, measured on 2026-12-22.

| Area | Matched | Total | Output differences | SQLSTATE differences | Unsupported |
|---|---:|---:|---:|---:|---:|
| Clients | 132 | 136 | 4 | 0 | 0 |
| DDL | 388 | 391 | 3 | 0 | 0 |
| Queries | 962 | 962 | 0 | 0 | 0 |
| Session | 843 | 844 | 1 | 0 | 0 |
| Types | 1,586 | 1,586 | 0 | 0 | 0 |
| Total | 3,911 | 3,919 | 8 | 0 | 0 |

The eight: four clients ask for `version()`, which names rattleDB; which
duplicate key CREATE UNIQUE INDEX reports when there are several; the error
position, though not the message, of an unknown and of a repeated column in
PRIMARY KEY; and the last digit of `tan(4)`.
[The corpus README](../tests/regress/README.md) says how to run it.
See the [client checks](catalog.md#reproducing-client-checks) for psql and
pg_dump.

## Rules

[Rules](rules.md) behave as in PostgreSQL, except that an action's own
result set isn't sent, and functions in actions are found by name in the
creator's `search_path`; the page lists the rest.
`tests/e2e/cases/rules.sql` records it.

## Index access methods

Hash, GIN and GiST indexes and exclusion constraints are described in
[indexes](indexes.md). `tests/e2e/cases/am_indexes.sql` records 166
statements from PostgreSQL 17.11: catalog rows, `indexdef`, EXPLAIN shapes,
results, option errors and exclusion conflicts. `tests/e2e/am_diff.py`
replays 600 random rounds (5,875 queries over 12 scenarios) against both
servers with 0 mismatches. Fourteen isolation schedules recorded from
PostgreSQL cover conflicting, deleted, moved and deferred exclusion keys.
`tests/crash/indexes.py amfuzz` compares indexed and unindexed copies, and
`amcrash` kills the server during builds and private commits.

Known differences: the physical layouts, hash codes, btree_gist OIDs
(fixed, and fewer classes than PostgreSQL's 26), the absent GIN pending
list, [BRIN, SP-GiST](indexes.md#brin) and geometric GiST indexes kept as
B+trees, and `bloom`'s hashed pairs in place
of signatures. `ON
CONFLICT DO NOTHING` does not arbitrate hash or GiST exclusion constraints:
the insert raises `23P01` (`42704` with `ON CONSTRAINT`) where PostgreSQL
skips the row.

## Table inheritance

[Inheritance](inheritance.md) (`INHERITS`, `ALTER TABLE ... [NO] INHERIT`,
`ONLY`, merged columns and constraints, the cascade of ALTER TABLE and DROP
TABLE) matches PostgreSQL 17 in two e2e files, `inheritance` (184
statements) and `inheritance_ddl` (134). Known differences: rattleDB takes
no shared locks on temporary children, so `pg_locks` lists none; the rest
are in [inheritance.md](inheritance.md#differences).

## ORM test suites

The frameworks' own test suites run twice on the same machine with the same
settings, once against PostgreSQL 17 and once against rattleDB. A gap is a
test that passes on PostgreSQL and not on rattleDB. All four ran on a build
of 0.5.0-alpha on 2026-12-27. SQLAlchemy ran its `dialect/postgresql`, `sql`, `orm`, `engine`
and `base` tests, Django everything, Prisma and Rails their PostgreSQL tests.

| Suite | PostgreSQL passes | rattleDB passes of those |
|---|---:|---:|
| SQLAlchemy 2.1.10 | 33,110 | 33,108 |
| Django 6.1.4 | 14,294 | 14,285 |
| Prisma 7.10.1 | 1,338 | 1,337 |
| Rails 8.1.4.1 Active Record | 10,158 | 10,150 |

The gap in Prisma is a `citext` column. Its driver adapter for `pg` knows
neither that type nor, from its number, that it is an added one: it takes only
OIDs from 16384 for those, and rattleDB's extension types have fixed OIDs
below that.

Of the 8 gaps in Rails, 6 need foreign tables. The others write to
`pg_depend` and go on after a serialization failure inside a savepoint.

The gaps in SQLAlchemy and all but two of the 9 in Django need collations
rattleDB doesn't have: `en_US` and the ICU ones. The other two are a foreign
data wrapper and the order of ties in `ORDER BY field[1]`.

The order of ties is not a gap that can be closed: neither server promises
one, and PostgreSQL's is that of its unstable quicksort over the nine rows.

## ORM catalog queries and time zones

[Qualified names](query.md#qualified-names) (`schema.table.column`,
`rattledb.schema.table.column`, `schema.table.*`, `OPERATOR(pg_catalog.=)`
including with ANY/ALL) and [named IANA zones](datetime.md#named-zones)
match PostgreSQL 17 in three e2e files: `qualified_names` (111
statements), `timezones` (127: ten zones in both hemispheres, DST gaps and
overlaps in 2024 and 2038-2100, abbreviations, AT TIME ZONE both ways,
`pg_timezone_names`/`pg_timezone_abbrevs`) and `orm_reflection` (63:
the SQLAlchemy 2.x PostgreSQL dialect's has_table, has_sequence,
has_schema, schema/table/view/sequence names, view definition, columns,
enums, domains, primary key, unique, foreign key, check, index and
comment reflection, and Django's table list, table description,
sequences, relations and constraints introspection). A pg_dump 17 dump
of a timestamptz table taken under Australia/Sydney restores identically
into rattleDB and PostgreSQL under America/Chicago.

Known differences, kept out of those files:

| Case | PostgreSQL 17 | rattleDB |
|---|---|---|
| Whole row of a table in an error message (`upper(t)`, `max(t)`, `t + 1`) | names the row type | says `record` |
| `pg_typeof` of a `record` variable, or of a domain variable | the row type, the domain | `record`, the base type |
| `t.f` for a built-in function `f` other than `count`, `to_json`, `to_jsonb` and `row_to_json` | accepted | 42703 |
| `DROP TYPE` of a type that a `CHECK` or an index names only after `RETURNING` | not always recorded: it can drop the type and then fail with `cache lookup failed` | 2BP01 |
| A SQL function returning `record` whose columns don't match the call | 42P13 or 22001 with a `during startup` context, before its statements run | the same error without the context, after they ran (and are rolled back) |
| Collations that don't compare bytes (`en_US`, ICU, nondeterministic) | accepted | 42704, or 0A000 for `CREATE COLLATION` ([settings](settings.md#collations)) |
| Conflicting implicit collations, and explicit ones across `CASE`, `UNION` or function arguments | 42P22, 42P21 | accepted |
| `gist_hstore_ops` | GiST index | 0A000 |
| `gist_ltree_ops`, `gist__ltree_ops` | GiST index | read the whole column |
| GiST, SP-GiST and hash indexes and exclusion constraints over a range type made by CREATE TYPE | built | refused: 0A000 |
| A range type's `COLLATION` other than C, and `SUBTYPE_OPCLASS` other than the subtype's default | used | 0A000 |
| `ALTER TYPE` of a multirange made by CREATE TYPE | changes it | 0A000 |
| Constructors of a range type after `SET SCHEMA` | stay in the old schema | follow the range type |
| A constructor of a range type made by CREATE TYPE in a generated column, an index expression or predicate, or a domain's default or check | accepted | 42883 |
| Dropping a `subtype_diff` function that a range type names | refused: 2BP01 | dropped; pg_range keeps no reference |
| GiST and SP-GiST over the [geometric types](geometry.md) | bounding boxes, KNN ordering | read the whole column; `<->` order is a sort |
| `UPDATE ... SET b[1] = point` that puts a box's corners out of order | keeps them as assigned | stores the upper right one first |
| `IS DISTINCT FROM`, `NULLIF` and array equality over geometric values | 42883 | accepted |
| Ordered-set and hypothetical-set `CREATE AGGREGATE`, temporary aggregates and operators | accepted | 0A000 |
| Built-in support function of an aggregate or operator outside the listed ones | accepted | 42883 |
| `CREATE OPERATOR CLASS`, `OPERATOR FAMILY` | accepted | 0A000 |
| Operator naming a commutator or negator that doesn't exist yet | shell operator | the name is kept, no row |
| `DROP OPERATOR` of one that only a table expression stored before rattleDB recorded operators uses | refused (2BP01) | accepted: the stored expression holds only the function or the written name |
| An index over `x op ANY (...)` with a user's operator | built | 42883 |
| `ALTER OPERATOR ... SET SCHEMA` of one that a view uses | the view follows | accepted: the view looks the written name up again |
| A built-in function over a type with an implicit cast (`abs(money2)`) | takes it | 42883 |
| `pg_temp.x` in CREATE TYPE, DOMAIN, FUNCTION, PROCEDURE and AGGREGATE | temporary object | refused: only relations can be temporary |
| `pg_get_viewdef` of a view with SQL/JSON aggregates, `row(t.*)`, a SEARCH or CYCLE clause or a VARIADIC argument | prints the parsed query | prints the source text |
| `AT TIME ZONE`, `TRIM` and `SUBSTRING ... FROM` in a stored CHECK, default or index expression, printed back | SQL syntax | the plain function call |
| `COPY ... (ENCODING ...)` and `convert*` with an encoding of several bytes, such as EUC_JP or GBK | converts | 0A000 |
| A system column in COPY's WHERE | accepted | 42703 |
| `COPY ... PROGRAM` | superusers | 0A000 |
| COPY with a server file inside a function | runs | 0A000 |
| `XMLTABLE`, `XMLSERIALIZE ... INDENT`, the `table_to_xml` family, XPath's `namespace` axis and `id()` ([XML](xml.md#xpath)) | supported | 0A000, or 42883 for the family |
| Columns of type `int2vector` and `oidvector` | accepted | 42704; the catalogs' own columns print as in PostgreSQL |
| A missing function called with its database, `db.public.f(1)` | the message names `db.public.f` | the message names `public.f` |
| A recursive query whose arms are `varchar(n)` or `char(n)` and another string type | 42804, for the lengths differ | runs, without a length |
| An error in an enum, composite, domain, `oid` or `reg*` parameter | at Bind, with the parameter in CONTEXT | at Execute, without CONTEXT |
| `coalesce(name_column, "char_column")` | 42804 | the `name` value |
| A view or `CREATE TABLE AS` column made of `NULL::anyarray`, `anyelement`, `"any"`, `record` or `cstring` | 42P16 | a `text` column |
| `CASE ... THEN NULL ELSE name_col END` over a system catalog's column | name | text |
| A `"char"` value of 128 to 255 in `ORDER BY`, `<` and `>` | sorts after ASCII | sorts as its text, `\377` |
| `pg_current_snapshot()` and `txid_current_snapshot()` on a standby | the transactions the primary runs | 0A000; the primary doesn't send them |
| `pg_export_snapshot()` in a transaction that has created or changed tables, functions or other definitions | exports the state without them | 0A000 |
| `pg_export_snapshot()` inside a PL/pgSQL block with `EXCEPTION` | 25001 | exports |
| `pg_xact_status()` and `txid_status()` of a transaction from before the server started or was promoted | its outcome while the commit log keeps it | NULL, as for one that is too old |
| `view_definition` in `information_schema.views` for the system's views | the query | NULL |
| `information_schema.table_privileges`, `column_privileges`, `table_constraints`, `key_column_usage`, `view_table_usage` | list the system catalogs too | list the user's relations only |
| `SELECT` from `pg_config` by a role with `pg_read_all_data` | 42501 for its function | allowed |
| `pg_column_size` | the bytes stored | for a [packed](store.md#packed-values) `text`, `varchar`, `bytea`, `json` or `jsonb` value of a table the bytes it takes, which differ a little from PostgreSQL's; for all others what PostgreSQL would need before compression, as rattleDB's rows are laid out differently |
| `SET COMPRESSION` and `default_toast_compression` | choose pglz or lz4 | recorded only: there is one method |
| `wal_compression` | `pglz`, and `lz4` and `zstd` if built with them | `pglz`, `on` and `off`; `pglz` is a form of rattleDB's own ([settings](settings.md#wal_compression)). It counts from the next transaction on |
| Long values of other types, such as arrays, `xml` and `char(n)` | compressed | stored as they are |
| More than 500 `UNION`s in a chain, 128 queries nested in each other, or nested expressions over 5,000 operators deep in total (long chains of AND or OR don't count) | accepted while its stack allows | 54001; a VALUES list has no such limit |
| A select-list sub-query repeated through `GROUP BY`, `ORDER BY` or `WITH RECURSIVE`, nested until its copies hold more than 4,096 queries | accepted | 54001 |
| `ALTER COLUMN TYPE` of a partitioned table's column that a foreign key references | changes both | 0A000 |
| An SQL-standard body with `INSERT`, `UPDATE`, `DELETE` or `MERGE` inside `WITH`, after one of its columns or tables is renamed | keeps working; the relations count as dependencies | 42703 or 42P01 at the next call; they don't |
| `pg_constraint.conbin` | a node tree | the expression as SQL text |
| `select` of a constant that a domain's check refuses | the row description, then the error | the error alone |
| tzdata | as built | host files under `--timezone-dir` |
| SQL/JSON in a stored expression's text (`pg_get_constraintdef`, `pg_get_indexdef`, column defaults) | shows the types that literals and the context item are cast to, as in `JSON_VALUE('1'::text, …) = 'x'::mood` | leaves those casts out |
| SQL/JSON in a view's text (`pg_get_viewdef`) | prints JSON_TABLE, the JSON aggregates and every PASSING path | prints scalar forms only; a view over JSON_TABLE has no definition text |
| `JSON_ARRAY(query)` whose column is an array | nests each array | flattens the elements |
| The path name `AS name` in JSON_TABLE | appears in plans and view text | only checked for duplicates |
| `JSON_SERIALIZE` of a `jsonb` value | returns the value's binary form as text | returns its JSON text |
| SQL/JSON nested about 200 calls or `NESTED PATH`s deep, or `IS JSON` on a document about 100 levels deep | accepted | 54001 from the parser; `IS JSON` says false |
| `PREPARE` of a statement that the role may not run | accepted; `EXECUTE` fails | 42501 already at `PREPARE` |
| `PREPARE TRANSACTION` when a deferred trigger's function changes the schema | accepted | 0A000 |
| `'jan-5 2026'::date`, `'10:20 2026-01-01 abc3'::timestamptz` (a made-up zone name after a date that follows the time) | 22007 | accepted |
| A function called in an UPDATE changes a row that the statement has already passed | both changes apply | 27000, because every row's new values are computed before the first is written |
| A function called in a `SELECT … FOR UPDATE` changes a row that the query has already found | the row is in the result | it is left out: rows are locked after all of them are found |
| MERGE on a row that an earlier query of the same WITH deleted | 21000 | takes the row as not matched |
| BEFORE STATEMENT triggers of several writers in one WITH | fire as each writer starts | may fire in another order |
| A deferred constraint trigger and a deferred foreign key of the same transaction | run in the order of the changes | the foreign keys are checked first |
| AFTER ROW triggers of a writer in a WITH and of the query that reads its rows | fire in turns, row by row | the writer's fire first |
| `login` event triggers | run at login | `CREATE EVENT TRIGGER ... ON login` returns `0A000` |
| `CREATE LANGUAGE ... HANDLER` other than PL/pgSQL's own, and replacing PL/pgSQL without `TRUSTED`, `INLINE` or `VALIDATOR` | changes the languages | error `0A000` |
| A user operator before `ANY` or `ALL` in a stored definition | the operator found at creation | looked up in the search_path of each use |
| `pg_type.typdefault` of a default with a user operator whose schema is not in the search_path | the text printed at creation | printed with `OPERATOR(schema.op)` |
| Deferrable UNIQUE and exclusion constraints under `session_replication_role = replica` or `DISABLE TRIGGER ALL` | not checked, since internal triggers do it | enforced |
| The internal triggers of foreign keys in `pg_trigger` | listed | not listed; `ENABLE` and `DISABLE TRIGGER ALL` do switch the keys |
| `DROP TABLE a, b` in `pg_event_trigger_dropped_objects()` | lists `b` first | lists `a` first |
| `time(7)` and the like in a column definition | warns twice | warns once |
| A quoted name that starts with `#user:` or `#type:` | accepted | 42939; stored definitions use these |
| `client_encoding` with several bytes for a character, such as EUC_JP, SJIS or GBK | converts | 0A000 (22023 at login) |
| `CREATE INDEX ... USING` an index access method made with `CREATE ACCESS METHOD` | builds the index | 42704 |
| `default_table_access_method` naming such a method, as `pg_dump` writes for its tables | accepted | refused; only `heap` |
| `ALTER TABLE ... SET ACCESS METHOD` | rewrites the table | records the method: every table method stores rows the same way |
| Column default of an interval type, printed back | `'...'::interval day to second` | the text as written, `::interval` |
| `oid`, `name` and `reg*` values ([how they are stored](objects.md#object-identifier-types)): arithmetic on `oid`; a `reg*` field in the text of a whole row; an untyped literal for a `reg*` field in `ROW(...)::t`; `RAISE` of a `reg*` variable | `42883`; prints the name; read by its input rules; prints the name | accepted; prints the number; `22P02`; prints the number |
| `CREATE CAST` from `oid`, `name` or a `reg*` type | makes the cast | warns that the source is a domain and ignores the cast |
| Row type of a system catalog as a column type (`c pg_namespace`) | accepted | 42704 |
| `DROP TABLE` of one whose row type columns use: views over those columns in the DETAIL | listed | left out; CASCADE drops them all the same |
| `INSERT ... SELECT s FROM (subquery) s` into a column of a composite type, and `ROW(...)` without a cast in an `INSERT ... SELECT` | 42846 | accepted when the fields fit |
| `SET EXPRESSION` and `DROP EXPRESSION` on one column in the same statement | 55000 in either order | runs them as written |
| `JOIN ... USING` of a `date` after the year 294276 and a `timestamp` or `timestamptz` | joins, and fails only if it has to show such a date in the merged column | 22008 |
| An index on a composite type with a `json` field | 42883 once it has to compare two rows | 42804 at `CREATE INDEX` |
| `ALTER TABLE` after two rows with the same value of a `DEFERRABLE INITIALLY DEFERRED` unique key, in the same transaction | 55006 | accepted; the commit still reports 23505 |
| `ALTER TABLE` while a cursor of the same transaction reads the table | 55006 | accepted; the cursor goes on with the old rows. If the ALTER wrote every row of about 1,000 or more anew, `WHERE CURRENT OF` that cursor fails with 40001 |
| Two volatile defaults in one `ALTER TABLE`, such as two columns with `DEFAULT random()` after `setseed()` | values are drawn row by row | values are drawn column by column |
| Foreign keys that reference a partitioned table, in `pg_constraint` | one more row for each partition | one row |
| `ROW(1, 'x'::text)` in a stored default, printed back | keeps the cast | `ROW(1, 'x')` |
| A stored `pg_catalog.f(...)` call when a user function shadows `f` | stays built in | resolved by name again |
| An index or constraint over `date(x)`, `int4pl(a, b)` and other functions behind a cast or operator, printed back | the call | the cast or operator, such as `(x)::date` |
| `char(n) ~ 'x$'` | matches against the padded value | strips the padding first (`LIKE` keeps it) |
| The notice of `DROP EXTENSION ... CASCADE` | every object dropped | those that use the extension itself |
| `TABLESAMPLE` | its own row choice | another; the same seed still repeats |
| Extended statistics | dependencies and MCV lists, used by the planner | `n_distinct` only, not used by the planner |
| `pg_depend` for a user operator in a view | the operator | its function |
| Counters of `pg_stat_io`, `pg_stat_slru`, `pg_statio_*` and of the views about WAL receivers, recovery conflicts and progress | counted | 0 or no rows; `stats_reset` is NULL |
| `pg_jit_available()`; `icu_unicode_version()`; `pg_collation_actual_version` and `pg_database_collation_actual_version` | depend on the build | false; NULL; NULL |
| `pg_split_walfile_name` | segments of 16 MB by default | segments of 1 MB, as its WAL file names have |
| `pg_tablespace_size('pg_global')` | the shared catalogs | 0 |
| The domains `information_schema.cardinal_number`, `character_data`, `sql_identifier`, `time_stamp` and `yes_or_no` | types | 42704 |
| `information_schema.sql_features`, `sql_implementation_info`, `sql_parts` and `sql_sizing`; `pg_shmem_allocations`, `pg_backend_memory_contexts` | present | 42P01 |
| Built-in rows of `pg_conversion` | 128 | the 68 between UTF8, encodings with one byte for a character and each other, with `conproc` 0 |
| Descriptions of built-in operators and casts' functions, as `\do+` shows | present | NULL |
| A view or `CREATE TABLE AS` column computed in a subquery or CTE and passed through, and the `pg_depend` row of a column collation | the collation of the expression | the default |
| `CREATE TABLE x AS` a query of `pg_class` | the query doesn't see `x` | it does; a materialized view's query doesn't, where PostgreSQL's does |
| `pg_rewrite.ev_action` | the query as a node tree | `<>` |
| `stxkeys` and `pg_ndistinct` numbers after `DROP COLUMN` | keep the columns' numbers | follow the columns' new places, as all `attnum`s here |
| A text, `bytea` or json value over 1,073,741,823 bytes | mostly XX000 "invalid memory alloc request size", 54000 in some functions | 54000 always |

Error fields, type names, parameter types and these catalog rows are compared
with PostgreSQL in `error_fields`, `reg_types`, `orm_catalog` and the protocol
transcripts. Known differences: `timestamp(9)` is cut to 6 without the warning,
`generic_plans` counts only statements without parameters, and EXPLAIN of a set
operation has no `Subquery Scan` nodes.

## Two-phase commit

[`PREPARE TRANSACTION`](mvcc.md#two-phase-commit), `COMMIT PREPARED` and
`ROLLBACK PREPARED` work with `max_prepared_transactions` above 0.

| Case | PostgreSQL 17 | rattleDB |
|---|---|---|
| `PREPARE TRANSACTION` after DDL, after making, removing or extending a large object by a page, or after an UPDATE with more changes than a [write set](locks.md) may hold | accepted | 0A000, and rolls back |
| A prepared transaction with a statement that ran on the [serialized path](locks.md#what-runs-privately) | blocks the rows it wrote | holds writer admission, so every other writer of the database waits |
| Such a transaction's `xmin` after COMMIT PREPARED | `pg_prepared_xacts.transaction` | a newer ID |
| A prepared transaction that wrote rows, then a serialized write of the database, such as DROP VIEW or ALTER TYPE | waits only on the tables it uses | waits for any table |
| SSI conflicts of a prepared serializable transaction after a restart | still checked | forgotten; its row locks remain |
| A prepared transaction that wrote to a table with an exclusion constraint, after a restart | blocks the values it wrote | every other writer of that table waits |
| A standby read of a table a prepared transaction truncated | waits for its lock | reads the committed rows |
| `DROP DATABASE` of one with prepared transactions and other sessions | names both in DETAIL | reports the sessions first |

## Concurrent transactions

[Private writers](mvcc.md) use the committed statement cut in READ
COMMITTED and READ UNCOMMITTED. REPEATABLE READ keeps its first query
cut. [Row locks](locks.md) support all four modes, OF, NOWAIT and
SKIP LOCKED. Plain INSERT, UPDATE and DELETE, ON CONFLICT upserts,
sequence calls and serial or identity defaults, locking SELECT and
LOCK TABLE run privately, with the triggers and referential actions
they cause, and so does DDL that makes
[new objects](locks.md#new-objects), [changes a
table](locks.md#changing-a-table), comments, grants, revokes and replaces
functions and views, as do MERGE and COPY FROM, and DO, CALL and `SELECT f()`
if the code only changes rows; routines that write while a query reads rows,
that contain DDL, COMMIT or ROLLBACK, and other DDL serialize writers (the
[full list](locks.md#what-runs-privately)), also those of other databases,
until their transaction ends. Two transactions that have both
written or defined something and then both need that serialized path can't
both go on: one gets `40P01`, also where PostgreSQL has no conflict, as
between two migrations that each add a column to a partitioned table or drop functions. A REPEATABLE
READ transaction that writes after another committed a private GRANT,
COMMENT or replacement gets `40001`, where PostgreSQL goes on. Two transactions that create the
same name get `42P07` or `42710` where PostgreSQL raises `23505`. Upserts wait for
in-progress conflicting writers and raise `21000` and RR `40001` as
PostgreSQL does. [COPY FROM](locks.md#copy-from) reads all of the data
before it writes, so it reports a bad row only at the end. nextval is cluster-wide and never reissues a value
after rollback or crash. Transactions get their ID at the first write
(txid_current, backend_xid). pg_locks and Lock wait events follow PostgreSQL's
transactionid/tuple shape. A stale RR upgrade to serialized execution
can still raise `40001` on unrelated changes. A database that has outgrown
its memory for snapshots and the scratch file keeps only a limited amount of
[old row versions](mvcc.md#snapshots-that-read-the-store): a REPEATABLE READ
transaction that needs more gets `40001`, and a cursor `53200`. A transaction
that exceeds its write-set allowance while others wait for its rows, or while
another one does the same, can end in `40P01`. Until such a database has snapshots after a start, a REPEATABLE READ or SERIALIZABLE
transaction that has waited for its client for more than 100 ms gets `40001` if
others have committed meanwhile, and `DROP`, `ALTER` and `TRUNCATE` wait for
open READ COMMITTED transactions, whatever tables those have read
([why](mvcc.md#without-an-image)). SERIALIZABLE runs
concurrently with predicate-locking [SSI](mvcc.md#serializable-snapshot-isolation),
raising `40001` on write skew, phantom write skew, read-only anomalies
and 3-transaction rw-cycles while reporting `SIReadLock` in `pg_locks`.
Such a failure inside a savepoint ends the whole transaction: after
ROLLBACK TO SAVEPOINT every statement gets `40001` again, where PostgreSQL
sometimes lets the transaction go on.

The [isolation runner](../tests/isolation/run.py) matched all 8,996
steps in 920 schedules recorded on PostgreSQL 17.11, including
sequences, MERGE against concurrent writers, upserts in both orders under RC and RR, 13 SERIALIZABLE/SSI
schedules, transaction IDs and wait events. The admission test also
drained 1,000 jobs exactly once across eight workers. The
[serializability checker](../tests/isolation/serializable.py) found no
dependency cycle among random concurrent SERIALIZABLE transactions.

## Databases

[Several databases per cluster](databases.md) follow PostgreSQL 17:
the 117-statement `databases` e2e case (CREATE/ALTER/DROP DATABASE,
templates, CONNECT, settings, `\c` failures, cross-database names) and
the createdb, dropdb, `psql -l`, `\l`, `\l+`, `\c`, `\conninfo`,
`pg_dump -d` and `pg_dumpall` round trips match. Deviations:

| Behaviour | rattleDB | PostgreSQL |
|---|---|---|
| Encodings other than UTF8, ICU, `OID` option | `0A000` (ICU and `OID` before the duplicate-name check) | accepted |
| Unknown locale names with a template other than template0 | `22023` from the template check | `42809` (no such locale) |
| `pg_database_size` | bytes of the database's own files | includes FSM, VM and directory overhead |
| `pg_stat_database` counters | 0 (only `numbackends` is live) | counted |
| `db.schema.name` inside routine bodies and views | `0A000` even for the current database | resolves the current database |
| A login racing DROP DATABASE | admitted, then `3D000` at its first statement | refused at login (`3D000`) |

## Transport

[Native TLS 1.3](tls.md) is experimental and disabled by default.
rattleDB supports SSLRequest, PostgreSQL 17 direct TLS with ALPN `postgresql`,
SCRAM-PLUS and encrypted cancellation. GSS encryption is declined.
[Statistics](statistics.md): `ANALYZE` and `VACUUM` with PostgreSQL 17 options,
durable `pg_statistic` and `pg_stats` that match PostgreSQL exactly for tables
that fit the sample, `pg_stat_user_tables/indexes` counters, and
`pg_stat_statements` with normalized text. `ANALYZE` reads beside writers, and
a background worker [analyzes changed tables](statistics.md#automatic-analyze).
There is no automatic `VACUUM`. Deviations are listed there.
`pg_stat_ssl` covers the current session. [Operations](backup.md) includes
live `pg_stat_activity` (with row and table lock waits as `Lock` wait
events), backend signals, physical sender and receiver
views, archival recovery and PostgreSQL 17 base backup transport.
WAL and data files remain rattleDB-specific. A recovery target before the
backup end fails with PostgreSQL's message as 55000 (PostgreSQL: FATAL,
no SQLSTATE); a missing target also fails as 55000.
No TLS 1.2, RSA certificates, client certificates or session tickets.
A [Unix socket](operations.md#unix-socket) is off by default, in one directory,
and always has the mode 0777: there is no `unix_socket_permissions` and
`unix_socket_group`. `peer` takes no map.

## Connections

`--max-connections` (default 100) limits sessions, the last
`superuser_reserved_connections` (3) of them kept for superusers
([limit](auth.md#connection-limit)). Differences: replication connections need
no slot and have no limit of their own (`max_wal_senders`), `reserved_connections`
is not there, and a socket that has not logged in is turned away when newer
ones need its place.

## PostgreSQL's command-line tools

`psql`, `createdb`, `dropdb`, `createuser`, `dropuser`, `pg_dump` in every
format, `pg_dumpall`, `pg_restore`, `pgbench`, `vacuumdb`, `reindexdb`,
`clusterdb`, `vacuumlo`, `oid2name`, `pg_basebackup` and `pg_receivewal` of
PostgreSQL 17 work. These don't:

| Tool | Why |
|---|---|
| `pg_recvlogical` | there is no logical replication |
| `pg_amcheck` | there is no `amcheck` extension |
| `pg_waldump`, `pg_controldata`, `pg_checksums`, `pg_resetwal`, `pg_rewind`, `pg_upgrade` | they read PostgreSQL's own files; the data directory here has another format |
| `pg_dump --quote-all-identifiers` | the setting `quote_all_identifiers` can't be turned on |

Monitoring queries on `pg_stat_*`, `pg_locks` and `pg_settings` work. The
views `pg_shmem_allocations` and `pg_backend_memory_contexts` and the
functions `pg_control_*()`, `pg_walfile_name_offset()`,
`pg_stat_reset_shared()` without an argument, `pg_stat_get_db_*()`,
`pg_is_wal_replay_paused()`, `pg_promote()`, `pg_xact_commit_timestamp()`,
`pg_filenode_relation()` and `pg_safe_snapshot_blocking_pids()` are missing.

## Migration and tool statements

SELECT INTO, unlogged tables, index maintenance, CLUSTER and the
[system columns](query.md#system-columns) are in. Differences:

- Unlogged tables are fully logged and replicated. Unlogged sequences give 0A000,
  also from `ALTER SEQUENCE .. SET UNLOGGED`.
- `deduplicate_items` is recorded and changes nothing. `siglen` is checked
  and reported, and sizes nothing. `WITH (..)`
  on a UNIQUE or PRIMARY KEY constraint takes only what it took before.
- A built-in type that a user type hides, with `pg_catalog` last on the path,
  is still shown without its schema.
- CONCURRENTLY takes the ordinary locks. CLUSTER moves no rows and, with
  VERBOSE, sends no INFO. REINDEX SYSTEM does nothing.
- There is no free space map on disk. After a start, inserts into a table of more
  than 64 pages use only its last page and new ones until a thread has looked at
  the others. The first insert that needs a new page starts that.
- `VACUUM` finds the free room of a table's pages and shrinks no file: empty
  pages at the end of a heap stay (PostgreSQL cuts them off). Index pages
  that became empty are used again, apart from inner pages and the first leaf
  under each ([btree](btree.md#pages-used-again)). `VACUUM FULL` rewrites the
  table and its indexes. A transaction with an older snapshot can't change the table's
  rows after it, even if it hadn't used the table (`40001`)
  ([space](statistics.md#analyze-and-vacuum)).
- [EXPLAIN](explain.md) takes every option and format, but has no costs and
  counts rows only for the whole statement. It shows [joins](explain.md#joins) as
  they run, which is not always PostgreSQL's way.
- An UPDATE that gives a column the same value in all rows right after ADD
  COLUMN [writes no rows](fills.md#the-same-value-in-a-new-column), nor does one that gives
  [every row a new value](fills.md#new-values-for-a-whole-column): `ctid` stays, `pg_locks`
  shows ExclusiveLock on the table until it commits, and a repeatable read
  transaction that began before it and then writes the table, or inserts rows that
  refer to it, gets 40001.
- The query of an `INSERT ... SELECT` ends before the first row is written, so an error in it
  comes before a duplicate key of an [earlier row](dml.md#many-rows).
- `xmin` is per transaction, not per subtransaction. `ctid` stays where an
  update fits in place. `cmin` and `cmax` are 0, `xmax` is 0 outside DELETE and
  ON CONFLICT DO UPDATE RETURNING, and `pg_typeof(cmin)` says `xid`.
- System columns are not available to MERGE's target, ON CONFLICT DO UPDATE's
  SET and WHERE, policies or trigger WHEN (42703).
- `count(DISTINCT xmin)` works, where PostgreSQL finds no ordering for `xid`.

## Drop dependencies

Dropping a sequence, function, type or schema restricts or cascades to the
definitions that use it. The `sequence_dependencies`, `object_dependencies`
and `stored_functions` cases record that; [sequences](dml.md#sequences) and
[routines](plpgsql.md#functions-in-stored-expressions) list what still
differs. The DROP SCHEMA notice omits views and foreign keys outside the
schema, and dropping several schemas gives one notice for each.

## Cursors

SQL cursors and PL/pgSQL cursors are in; see [queries](query.md#cursors) and
[routines](plpgsql.md#cursors). Differences from PostgreSQL:

- `WHERE CURRENT OF` works for [simple queries](query.md#where-current-of),
  not through views.
- Results are materialized at DECLARE: errors and locks come then, and the
  memory is held until the cursor closes.
- A cursor whose query shows the `ctid` of rows that its transaction changed
  makes other writers wait until the transaction ends.
- `CURRENT OF` can give 40001 for a row that its own transaction wrote, after a
  ROLLBACK TO ([details](query.md#where-current-of)).
- Backward fetches without SCROLL are decided by the query's shape.
- `FETCH`, `MOVE` and `CLOSE` reach SQL cursors, not protocol portals, and
  `pg_cursors` does not list portals.
- `refcursor` is `text`.

The `cursors` case, the cursor transcripts and four isolation schedules cover
them.

## Memory

PostgreSQL spills to disk. rattleDB holds a statement's rows in memory and
refuses a statement over `RATTLEDB_QUERY_MEMORY` with `53200`; see
[queries](query.md#memory). `work_mem` changes nothing.

## DISCARD

`DISCARD ALL | PLANS | SEQUENCES | TEMP` follows PostgreSQL 17, including
tags and errors; see [session reset](protocol.md#session-reset).
The `session_discard` case and six protocol transcripts cover it.

## Advisory locks and notifications

Both are in; see [advisory locks](mvcc.md#advisory-locks) and
[notifications](protocol.md#notifications). Differences from PostgreSQL:

- A session's notification queue holds 16 MB and overflowing it ends that
  session. PostgreSQL has one shared queue and fails the NOTIFY instead.
  `pg_notification_queue_usage()` is always 0.
- A client that takes no bytes for 30 s while being sent notifications is
  disconnected.
- A statement that holds the schema lock or the writer reservation while
  waiting for an advisory lock can end in 40P01 where PostgreSQL would wait.
  Run the transaction again.
- `pg_locks.virtualtransaction` is null.
- There is no `void` type: the functions that return it send its OID, but
  `pg_typeof` says `text`.
- At most 100,000 advisory locks per session in each scope.

The `advisory_locks` and `notify` cases, isolation schedules under
`advisory/`, `deadlock/` and `notify/` and protocol transcripts cover them.

## Roles and privileges

See [roles](roles.md) for SQL grants, role authentication, ownership, row
policies and remaining differences. These additions use tags 140 through 144
independently of the table definition format. The PostgreSQL 17 recordings
in `roles`, `role_matrix`, `role_security`, `predefined_roles`,
`role_membership_options` and `grant_options` exercise 1,095 statements.

## Full-text search

[Full-text search](search.md#limits-and-differences) lists the differences:
only the `simple`, `english` and `french` configurations are built in (other
languages raise `42704`), `0A000` for `CREATE`/`ALTER`/`DROP TEXT SEARCH
DICTIONARY`, `PARSER` and `TEMPLATE`, and built-in configurations can't be
changed. The `fts_*` and `search_*` e2e cases are recorded from PostgreSQL 17.11.

## Typed tables

`CREATE TABLE ... OF type`, `ALTER TABLE ... OF` and `NOT OF` work, and
`ALTER TYPE ... CASCADE` changes the typed tables with the type, and dropping
the type, its schema or its owner's objects with `CASCADE` drops them.
Identity and collation options on their columns raise `0A000`. The columns
keep the length and precision of the type's attributes.

## Extensions

[Extensions](extensions.md#differences-from-postgresql) lists what each
built-in extension provides and where it differs: pgcrypto has no OpenPGP, DES or Blowfish ciphers, and pg_trgm's
`gist_trgm_ops` orders no results by distance. ltree's GiST classes do not
narrow a search.
