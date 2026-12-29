# Generated keys and data changes

rattleDB stages ordinary DML privately and installs a transaction at a time.
Conflicting writers wait on [transaction locks](locks.md). Clients can
prepare statements against committed definitions while they wait.

## Sequences

CREATE SEQUENCE and ALTER SEQUENCE accept AS smallint, integer or bigint,
INCREMENT, MINVALUE, MAXVALUE, START, CACHE, CYCLE and OWNED BY.
ALTER also supports RESTART. A positive CACHE reserves up to that
many values for the calling session without crossing a cycle boundary.
Disconnects and restarts can leave gaps in the sequence.
Use nextval, currval, lastval, setval and pg_get_serial_sequence.
Sequence names participate in search_path, regclass and the shared relation
namespace. Serial and identity defaults use the counter's catalog OID.
ALTER TABLE SET SCHEMA moves owned sequences. DROP SCHEMA CASCADE drops them.

A stored expression that names a sequence depends on it: the literal given
to nextval, currval or setval, or cast to regclass, is kept as the sequence's
OID. DROP SEQUENCE reports 2BP01 while column or domain defaults, table or
domain CHECKs, row policies, views, routine argument defaults, SQL-standard
routine bodies or trigger WHEN conditions use it. CASCADE removes them; a
domain whose default uses the sequence goes with the columns of that type.
DROP TABLE, ALTER TABLE DROP COLUMN and DROP IDENTITY apply the same rules
to the sequences that they drop, as do DROP SCHEMA and DROP OWNED. There is
no dependency record: the drop reads the stored expressions.

DISCARD TEMP and the end of a session remove, without a notice, what depends
on a temporary sequence, so a permanent column loses that default. If the
server stops first, loading the database removes it.

The same rules apply to the user functions and types that stored definitions
use, and to generated columns, index expressions and index predicates that
call a function.

Generated column and index expressions don't pin sequence literals yet, so
they don't depend on those and fail when the sequence is gone. When several
objects are dropped at once, the lines of the detail can be in another order
than PostgreSQL's.
pg_sequence, pg_sequences, pg_class and information_schema.sequences expose
definitions. As in PostgreSQL 17 the last view omits identity sequences.

SERIAL, BIGSERIAL and SMALLSERIAL create owned sequences and NOT NULL
columns with nextval defaults. New SMALLSERIAL columns use native int2.
Opening an old DML directory converts its small-key tuples and rebuilds the affected indexes transactionally.

IDENTITY supports ALWAYS and BY DEFAULT. OVERRIDING SYSTEM VALUE permits
explicit values for ALWAYS. OVERRIDING USER VALUE generates identity
values even for supplied inputs. ALTER COLUMN supports ADD GENERATED,
SET GENERATED, DROP IDENTITY and RESTART. TRUNCATE RESTART IDENTITY
restarts owned sequences. Explicit inserts do not advance them.

CREATE TEMP SEQUENCE and serial or identity columns on temporary tables
use the owning connection's namespace. Each temporary counter lives in
memory and advances across rollback. RESTART allocates another local
counter so rollback can restore the previous one.

### Durability and replication

A catalog entry with tag 244, version 2 holds the permanent sequence OID
as its catalog key and encodes the counter relation OID, bounds, step,
start, cache, cycle and owner in its value. The counter is a dedicated
heap with one fixed-size (bigint, boolean) tuple at TID (0,0). The flag
distinguishes a pending start value from the last number issued.

A cluster-wide allocator in the store owns every live counter. Each
nextval runs PostgreSQL's nextval_internal under the store's state mutex:
it serves from values already logged ahead, and when fewer than CACHE
remain it writes the counter heap CACHE + 32 values ahead (SEQ_LOG_VALS),
stopping at a bound like PostgreSQL. The write is an
ordinary xid-zero PageRedo record with full images. The caller flushes
the WAL through it before the value leaves the store, so a crash resumes
past every value handed out; the gap is at most 32 plus the cache. A
clean shutdown writes each counter's exact in-memory value, so a restart
after `SIGTERM` continues without a gap, as in PostgreSQL. Private and
serialized writers, READ COMMITTED and REPEATABLE READ, all share the one
allocator; nothing is staged in a write set, so a savepoint rollback,
abort, crash or recovery undo never returns a value. pg_sequences and
`SELECT * FROM seq` show the live value and log_cnt.

A lease-less (private) commit whose session took counter values waits,
on a cluster with a synchronous standby, until the standby has the WAL
through the covering record; a standby promoted after acknowledging the
commit never reissues those values. A standby reads the counter heap
directly, so it shows the logged-ahead value with log_cnt 0 as
PostgreSQL does (the exact value until the first nextval after the
transaction that made the sequence), and refuses nextval and setval with `25006`; read-only
transactions also raise `25006`. setval logs the requested state with
log_cnt 0 and drops the session's cached range. Session-local currval
and lastval are shared with nested routines and survive rollback.
setval with false leaves currval alone. There is no new WAL kind and no
format change.

Creation and RESTART instead initialize a fresh heap transactionally.
Aborting a restart (or a DROP) restores the old relation, and its
counter continues from the last value handed out. CYCLE, setval and explicit
restarts can intentionally reuse values. The physical replication stream
carries both catalog and counter page edits. Promote a standby that
acknowledged the commit or has replayed through it. An asynchronous
standby behind the primary can lose both rows and counter advances and
then reissue values, as in PostgreSQL.

## Stored columns and indexes

    CREATE TABLE contacts (
        id int PRIMARY KEY,
        email text,
        deleted_at timestamptz,
        folded text GENERATED ALWAYS AS (lower(email)) STORED
    );
    CREATE UNIQUE INDEX live_email ON contacts (lower(email))
        INCLUDE (id) WHERE deleted_at IS NULL;
    INSERT INTO contacts(id,email) VALUES (1,'Ada')
        ON CONFLICT (lower(email)) WHERE deleted_at IS NULL DO NOTHING;

The catalog binds generation expressions against the complete column list.
They may use ordinary columns and immutable scalar expressions from the
stored-expression subset. A generated input, a subquery or a volatile
counter is rejected. DEFAULT requests generation. Direct values fail with
428C9. COPY of a table skips generated slots in both directions. Use COPY
of a SELECT to export them. BEFORE ROW triggers run before generation, so
constraints, excluded and RETURNING see the recomputed values.

`ALTER COLUMN ... SET EXPRESSION AS (...)` replaces the expression and
recomputes every row, rebuilds the indexes on the column and checks its
constraints again. `DROP EXPRESSION [IF EXISTS]` makes it an ordinary column
that keeps its values.

A partial index contains only rows whose predicate evaluates to true.
Updates remove the old entry and reconsider the new row. The same key
projection drives initial builds, uniqueness checks and startup audits.
INCLUDE columns appear in the definition and dependency checks. Scans
still fetch the heap tuple and the tree stores only key bytes and TIDs.
The engine accepts fillfactor as metadata and uses its normal page layout.
ALTER TABLE supports compound actions, ADD COLUMN IF NOT EXISTS, DROP
COLUMN IF EXISTS, ALTER COLUMN TYPE with USING, and RENAME CONSTRAINT.
A type change evaluates USING against each old tuple and rebuilds indexes.
ADD COLUMN leaves the rows as they are if all get the same value: no default,
or one without volatile functions, whose value is computed once and kept with
the column ([stored form](catalog.md#persistence-and-visibility)). The rows
are written again for a generated or identity column, a default that calls a
volatile function or any user-defined one, a column of a user-defined type
with a default or of a domain, and a value of more than 2,000 bytes. DROP
COLUMN always writes them again, and `atthasmissing` is false afterwards.
Several threads write the rows of a table of about 1,000 rows or more if the
expression has only built-in functions that may run in any order, `random()`,
`random_normal()`, `gen_random_uuid()` and `uuid_generate_v4()` among them. After
`setseed()`, and with `nextval`, user-defined functions or a domain, one thread
goes through the rows in their order ([store](store.md)).
VACUUM FULL and CLUSTER keep the value with the column, where PostgreSQL puts
it into the rows.
An UPDATE that gives every row the same value in such a column puts that value
with the column as well ([below](#the-same-value-in-a-new-column)).
REINDEX allocates replacement tree OIDs. So does a type change for the indexes
on the column, and in a table of less than about 1,000 rows for all.

### Assigning to a part of a column

`UPDATE t SET c.x = 1`, `SET c.lines[2].price = 5` and
`INSERT INTO t(id, c.x, a[1])` change a field of a composite column, an
element of an array, or any path of both (`crates/engine/src/places.rs`).
Several targets of one column apply in order, and the parts that no target
names keep their value, or are NULL in a new row. INSERT takes such targets
with VALUES, a query and in MERGE. DEFAULT can't fill a part (`0A000`).

### Copying a table's definition

`CREATE TABLE t (LIKE source [INCLUDING | EXCLUDING ...], ...)` lives in
`crates/engine/src/like.rs`. The columns take the place of the LIKE clause,
with their types and NOT NULL. `COMMENTS`, `COMPRESSION`, `CONSTRAINTS`,
`DEFAULTS`, `GENERATED`, `IDENTITY`, `INDEXES`, `STORAGE` and `ALL` copy the
rest; `STATISTICS` has nothing to copy yet. A copied default keeps using the
source's sequence, a copied identity gets its own. The source can be a table,
a view or a composite type.

### Storage parameters

`WITH (...)`, `ALTER ... SET (...)` and `RESET (...)`, `SET STORAGE`,
`SET COMPRESSION`, `REPLICA IDENTITY`, `n_distinct` and `CHECK ... NO INHERIT`
are checked, kept and shown in the system tables and by pg_dump
(`crates/engine/src/parameters.rs`). The storage engine has one page layout
and no separate TOAST tables (a [long row](store.md) stays in its table's
heap), so most change nothing about how rows are stored. Only `SET STORAGE EXTERNAL` and
`PLAIN` do: new long values of the column are not [packed](store.md#packed-values);
`toast.` parameters are checked and then dropped. Of the view options,
`security_invoker` and `check_option` take effect; `security_barrier` is only
recorded. Parameters of GIN and GiST indexes can't be changed later.

`ALTER TABLE`, `ALTER VIEW`, `ALTER MATERIALIZED VIEW` and `ALTER INDEX` accept
`IF EXISTS`.

## DML

INSERT VALUES and INSERT SELECT accept ON CONFLICT with a column list
or ON CONSTRAINT. DO NOTHING also works without a target. DO UPDATE
uses the final BEFORE INSERT tuple as excluded. A WHERE predicate can
reject a candidate. The executor tracks resulting TIDs to reject a
second change to a row in one command (21000). Inference compares bound
expressions and requires the index predicate's
conjuncts in the inference WHERE. An omitted target considers partial
indexes only when the proposed tuple qualifies.

Subqueries in RETURNING, ON CONFLICT DO UPDATE, MERGE actions and policy
checks read the tables as they were when the statement began: they see
neither the statement's own writes nor those of its triggers, to whatever
table. The search for the rows to change does the same after a BEFORE
STATEMENT trigger. Functions follow their volatility: a STABLE one reads what
the statement began with, a VOLATILE one the newest rows.

A transaction with a private write set keeps its view from before the first
write for this; the serialized path and temporary tables use copies of the
tables that are read. Differences from PostgreSQL that remain:

- On the serialized path a STABLE function in RETURNING sees the statement's
  rows, and so does the search for rows after a BEFORE STATEMENT trigger.
- STABLE functions in CHECK constraints and defaults see the newest rows.
- A sub-query with FOR UPDATE or FOR SHARE on a table that the statement
  writes is refused there (0A000).

The sub-queries and STABLE functions of a VALUES list are answered before the
first row is written; an error among them comes at the turn of its row. So a
`nextval` in a sub-query that reads a table comes before those of earlier
rows, where PostgreSQL takes them in the order of the rows. A sub-query over
no table keeps that order.

INSERT, UPDATE and DELETE support RETURNING expressions, including binary
portals and PL/pgSQL INTO. UPDATE FROM and DELETE USING materialize the
source using the SELECT join executor. Each target row uses the first
match in execution order. Make the match unique for deterministic results.
A bare star includes joined inputs. Use target_alias.* for only the target.

### Many rows

An UPDATE that changes no key, in a table of 64 rows or more, makes the new rows in
several threads, by the rules for [parallel scans](parallel.md#when), locks them
together and writes them as one block (`trigger/renewal.rs`). For a row that
somebody else has, it waits, and computes that row anew from what it has become, as for a
single row. The statement goes row by row if

- it has RETURNING, a system column, a sub-query, a volatile or user-defined
  function, or sets a part of an array;
- the table is temporary, partitioned, inherited or behind a view, or it has a
  row trigger, a row level security policy, a generated column, or a
  column of a domain or a user-defined type;
- a SET column is in an index or a foreign key, or an index of the table is
  partial, over an expression or not a B-tree;
- an unfinished statement around it, such as one that called a function with
  this UPDATE, may still come to the table's rows;
- the transaction is SERIALIZABLE or has added rows before, to any table.

A DELETE of 1,000 rows or more, and at least one in 64 of the table's, finds them in
several threads, too. It locks the rows together, then their keys, and takes them away
as one block that knows only their addresses (`trigger/erasing.rs`). It waits for rows
that others have as an UPDATE does. The rows go one by one if

- it has RETURNING, USING, a system column, a sub-query that is still to be run, or a
  volatile or user-defined function;
- the table is temporary, partitioned, inherited or behind a view, or it has a
  row trigger, a trigger with a transition table, a row level security policy or a
  foreign key on either side;
- an index of the table is partial, over an expression or not a B-tree;
- one of the last two points of the list above holds: an unfinished statement around it,
  or a transaction that is SERIALIZABLE or has added rows.

An `INSERT ... SELECT`, and an INSERT of many rows in VALUES, keep new rows that passed
their checks and write them together, as COPY does (`trigger/gather.rs`): first 1,000 or
1 MB of them, then eight times as many each time, up to 64 MB or a 32nd of
`RATTLEDB_SNAPSHOT_BYTES`, whichever is more. From 1,000 rows on they are written as one
block (`crates/store/src/bulk.rs`): several threads encode the rows, sort the keys of each
index and compare them with each other and with what is there, and one lock holds for all
the keys. If a key is taken or somebody else has it, nothing of the block is written, and the
rows go in one after the other: so the error names the row that PostgreSQL's would, and the
statement waits at the same row. Rows don't wait for each other at all, but are written
one by one, if

- the INSERT has RETURNING or ON CONFLICT, or an expression that calls a function that is
  volatile or the user's own, but for the numbers of a sequence in a unique key;
- the table is partitioned or behind a view, or it has a BEFORE ROW trigger, a row level
  security policy, an exclusion constraint, a column of a domain, or a CHECK constraint
  or an index that calls the user's functions;
- the transaction is SERIALIZABLE, or the table is temporary.

They wait, but aren't one block, if an index is partial, over an expression or not a
B-tree, or belongs to a deferrable constraint. Foreign keys, AFTER triggers and transition tables
see the rows after they are written, as usual.

The query of an `INSERT ... SELECT` ends before the first row is written. So its own error,
such as a division by zero in the 500th row, comes before a duplicate key in the 100th.
PostgreSQL reports the duplicate.

#### The same value in a new column

    ALTER TABLE t ADD COLUMN state text;
    UPDATE t SET state = 'new';

After such an ADD COLUMN the stored rows end before the column, and all of them
have one value there, which the table's definition keeps. An UPDATE that gives
every row the same new value replaces it in the definition and leaves the rows
as they are, however many they are (`trigger/filling.rs`). Rows that hold the
column already, since somebody inserted or changed them after the ADD COLUMN,
get new versions as in any UPDATE. This works again and again for the same
column, until something writes all rows again: a DROP COLUMN, a type change, or an
UPDATE that changes most rows.

It takes a table of 1,000 rows or more, and an UPDATE

- that sets only columns that were added this way, to constants, parameters,
  `now()` and other expressions of built-in functions that aren't volatile;
- whose expressions, WHERE and the CHECKs on the columns read no other columns than
  such ones: `WHERE state IS NULL` is fine, `WHERE id < 100` isn't;
- that stands by itself: not in a function or a WITH, with no cursor open, and in a
  transaction block only if the block has the table for itself already, because it
  ran the ALTER TABLE;
- that meets none of the obstacles in the list above. A column of a domain or an
  enum, a value of more than 2,000 bytes, a repeatable read transaction whose
  block didn't alter the table, and more than a quarter of the rows with the column in
  them rule it out as well.

Otherwise, and when a value or a check fails, the UPDATE writes the rows as before.
It locks the table in the EXCLUSIVE mode until it has committed, which lets readers
go on. If somebody else is writing the table, it tries for 10 ms and then goes
the ordinary way too, so that nobody waits who didn't before.

`xmin` of the rows is the UPDATE's transaction ID, as in PostgreSQL, but `ctid`
stays. After something has written all rows again, `xmin` is that of the
rows' own last version. Whoever reads an older snapshot sees the older value.
`pg_attribute.atthasmissing` and `attmissingval` don't show a value that an UPDATE
put there. The first fill sets a bit in the control file, after which
versions before 0.7.0 refuse the directory ([catalog](catalog.md#persistence-and-visibility)).

#### Joins and sub-queries

A join with FROM is made by the session's thread. `WHERE id IN (SELECT ...)`, where
the sub-query reads nothing of the row around it, runs that query first in a table of
1000 rows or more. It looks the values up in an index on `id` if they are at most an
eighth as many as the table's rows. That holds for SELECT and DELETE, too.

`COPY (INSERT ... RETURNING ...) TO` sends the rows that the statement
returns, also for UPDATE, DELETE, MERGE and a WITH that contains one. The
statement runs like it does alone. Without RETURNING, or with rules that
make several queries of it or none, it fails with 0A000.

## Persistence

`CREATE UNLOGGED TABLE` and `ALTER TABLE ... SET LOGGED | UNLOGGED` record the
persistence and show it in `pg_class.relpersistence`, with PostgreSQL's foreign
key rules between the two kinds. The data stays fully logged, so it survives a
crash and reaches standbys, unlike in PostgreSQL. Unlogged sequences give 0A000.

## MERGE

`MERGE INTO target USING source ON condition` takes MATCHED, NOT MATCHED
[BY TARGET] and NOT MATCHED BY SOURCE clauses with UPDATE, DELETE, INSERT
or DO NOTHING, and RETURNING with `merge_action()`. It works in WITH, as a
data-changing CTE, in PL/pgSQL, in prepared statements and in EXPLAIN.
Each action kind is an ordinary INSERT, UPDATE or DELETE queue, so
constraints, triggers, row security, privileges and auto-updatable or
INSTEAD OF views behave as for those statements. All rows are decided,
and existing target rows locked, before any is written.

The source drives a nested loop. An ON equality between the first key
column of a plain index and a source column probes that index, unless a
NOT MATCHED BY SOURCE clause needs every target row. There are no other
join strategies, so EXPLAIN shows a nested loop, with the `Index Cond` or
`Join Filter`, where PostgreSQL may hash.

MERGE runs beside other writers, in a
[private write set](locks.md#what-runs-privately). A target row that a
clause will change is locked and waited for as for UPDATE and DELETE. In
READ COMMITTED a row that changed meanwhile is joined and the WHEN
conditions are tested again on its newest version; one that left the join
or was deleted leaves its source row NOT MATCHED, and the target row NOT
MATCHED BY SOURCE. REPEATABLE READ raises `40001`. An inserted key that
another transaction holds is waited for and raises `23505`.

Differences from PostgreSQL:

- Row security on a view's base table filters rows silently; it does not
  raise the USING-expression error.
- System columns cannot be used in WHEN conditions, and ON must be
  boolean.

## Constraints

CHECK fails only on false. NOT NULL, CHECK and unique indexes see the
tuple after BEFORE ROW triggers. CHECK expressions use the catalog's
expression codec. Use scalar expressions without subqueries.
ALTER TABLE supports ADD CONSTRAINT, NOT VALID, VALIDATE CONSTRAINT,
DROP CONSTRAINT and ALTER COLUMN SET or DROP NOT NULL. NOT VALID skips
the initial scan. SET NOT NULL, ADD CONSTRAINT and VALIDATE CONSTRAINT test
all existing rows. For a table with 500 or more, the server first counts the
rows that break the rule with a query over the packed columns, which
[several threads](parallel.md) read, and for a foreign key with one join. The
first broken row is looked for one by one, only if there is any. That way is
also taken from the start for a CHECK that calls a function of a user or joins
conditions of which one can fail (`a IS NULL OR 1 / a < 2`), for a foreign key
to a partitioned table, and for one whose columns have types such as `float8`
or an enum. Until a constraint is valid an UPDATE checks
a foreign key only for rows whose key it changes and for rows that the same
transaction wrote, so old rows without a parent can still be updated.

Foreign keys require REFERENCES on the parent table or every referenced
column, plus a primary key or a matching unique index. A column may have
another type than its key if both are whole numbers, both are text, or the
key is `numeric` and the column a whole number. They
support composite keys, MATCH SIMPLE and FULL, NO ACTION, RESTRICT,
CASCADE, SET NULL and SET DEFAULT. DELETE actions may name a subset
of columns for SET NULL or SET DEFAULT. [Below](#the-order-of-checks-and-actions)
is when each of them runs.
PRIMARY KEY, UNIQUE, btree exclusion and foreign keys support DEFERRABLE
and SET CONSTRAINTS. INITIALLY DEFERRED allows a transaction to repair a
violation before COMMIT or SET CONSTRAINTS IMMEDIATE. A name there may have a
schema; without one, the first schema on the search path that has it decides. Rows that functions,
procedures and triggers write are checked in the same way. Savepoints and
exception blocks preserve the modes and pending checks. Deferrable unique and exclusion checks
scan the affected table under the writer reservation. Deferred foreign
keys recheck only keys touched by writes or parent removals, in the order in
which the rows were written. RESTRICT and the actions can't be deferred.
UNIQUE NULLS NOT DISTINCT compares NULLs as equal. EXCLUDE supports
btree, hash and GiST (ranges, multiranges and btree_gist scalars); see
[indexes](indexes.md) for concurrency and deferrable checks.
Key probes and direct referential actions see all rows even under FORCE
ROW LEVEL SECURITY. Actions run as the child owner, including queued
triggers. SQL inside a trigger gets ordinary policy checks. A trigger
function declared SECURITY DEFINER still switches to its own owner.
A parent lookup probes a unique tree. Add an index whose
leading columns are the child key to avoid scanning the child table
for every changed parent key. DROP TABLE CASCADE removes dependent keys.
Drop dependent constraints before renaming or dropping their columns.

### The order of checks and actions

What a statement leaves to do when its rows are written is one queue, as in
PostgreSQL (`engine/settle.rs`). For each written row, in the order of the
rows, it has the AFTER ROW triggers and the foreign keys. PostgreSQL has
triggers for the keys as well and fires all of a row's triggers by name. Those
of the keys are called `RI_ConstraintTrigger_` and a number that grows, so
triggers whose names sort before that come first, then the keys from the oldest
to the newest, then the other triggers. The AFTER STATEMENT triggers come last.

- **An action** such as ON DELETE CASCADE changes the child rows when its turn
  comes. What these rows leave to do goes to the end of the queue. So long
  chains of tables need no stack.
- **NO ACTION and RESTRICT** look for child rows when their turn comes. So they
  find a row that the action of a newer key would have removed, and the
  statement fails. If two keys fail, the error names the older one. A child row
  that an older key's action has removed is no obstacle.
- **A child row's own check** finds what the statement and the actions so far
  have left of the parents. It is left out if the row is gone by then.
- **A BEFORE trigger** of the child table can keep an action from a row, which
  then refers to a parent that is gone. Only SET DEFAULT is checked again.

See [catalog formats](catalog.md#persistence-and-visibility) for table
version 6, extended tag 160 and the legacy readers. Primary and unique index names must be
free in the schema. PostgreSQL 17 allows CHECK and foreign key names to
repeat across tables. PL/pgSQL handlers can retrieve SCHEMA_NAME,
TABLE_NAME and CONSTRAINT_NAME for row constraint violations.

TRUNCATE CASCADE emits a notice for each additional table. All target
tables must pass TRUNCATE checks before the first BEFORE trigger fires.
Tables of more than a few pages get new, empty files
([store](store.md#many-rows-at-once)).
See [query execution](query.md#ctes-and-from) for data-modifying CTEs.

## Rows written twice

One statement changes a row at most once. `commands.rs` keeps a journal of the
rows written while a statement runs, by the statement itself, by functions it
calls and by triggers, so that a second write of a row can be told apart:

- Another query of the same WITH, or the same UPDATE or DELETE through a join,
  wrote it: the later write skips the row. ON CONFLICT DO UPDATE and MERGE
  fail with 21000.
- A function in WHERE, SET or RETURNING, or a BEFORE trigger, wrote it: 27000,
  and the statement is rolled back. A change of the row in an AFTER trigger
  avoids this.
- A row that another query of the WITH inserted isn't visible and is left
  alone.

A change that an exception block undid doesn't count. `pg_trigger_depth()`
tells a trigger whether another one caused it.

## Savepoints

SAVEPOINT records a store mark, settings and constraint state. The newest matching name
wins. RELEASE removes that mark and all newer marks. ROLLBACK TO undoes
newer work, restores settings, reloads catalog and index definitions and
retains the target mark. Failed blocks with a savepoint retain the outer transaction
so ROLLBACK TO can recover them. The error itself already undoes what was done
since the last savepoint and gives up its locks, so nobody waits for them until
the client answers. A block that has the store to itself keeps it. Existing compensation records cover
heap, index, registry and catalog undo before the final commit.

## Exercising recovery and concurrency

In a disposable build tree set TEST_TMPDIR to a scratch directory,
RATTLEDB_PORT to a free port and RATTLEDB_CHECK_INDEX to 1. Run
`python3 -B tests/crash/server.py dml 30` for repeated SIGKILL and
recovery with CACHE 7. After each kill the test checks sequence values,
commits, rolled-back DDL, cascades and row constraints.

Run `python3 -B tests/crash/server.py concurrent` for eight clients using
CACHE 5 and incrementing the same five keys. It checks all 800 generated
values and child rows, deletes the parents and verifies the cascades.
It then races 400 child inserts against parent deletes with RESTRICT.
Exactly one change must succeed for each key.

The extended protocol cases are in tests/e2e/protocol.py. To benchmark
prepared upserts, create the table specified in tests/clients/upsert.sql
and run `pgbench -n -c 4 -t 200 -M prepared -f tests/clients/upsert.sql`.
The workload chooses among sixteen keys and returns both columns.
On an initially empty table, sum(n) should be 800.
