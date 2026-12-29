# Query execution

The planner binds one SELECT level at a time. Source columns precede any
outer columns in the evaluation row. Aggregate slots grow from the front
of a separate result vector. Window and set-returning function slots grow
from the back, so late aggregate discovery in ORDER BY preserves indexes.

## Execution order

1. Bind FROM, choose a scan, and evaluate WHERE.
2. Update the groups, finish aggregate states, and apply HAVING.
3. Compute window columns for surviving rows.
4. Expand SELECT-list set-returning functions in lockstep and project.
5. Apply the final ordering, DISTINCT or DISTINCT ON, OFFSET, and LIMIT.

The conditions joined by AND in WHERE, HAVING or ON are not tested as written
but from the cheapest to the dearest, as in PostgreSQL (`quals.rs`). That
decides which error a query gives, if any: `WHERE 100 / i > 1 AND j = 5`
divides only for the rows with `j = 5`. The planner sorts them once, before
it chooses scans and indexes, and EXPLAIN shows the order.

- A condition costs what its operators and functions do: 1 for most, the `COST`
  of a function that a user made (100 unless given), 0 for constants, columns,
  AND, OR, `IS NULL`, `CASE` and `COALESCE`, and half of 1 for each constant of
  an IN list of up to 8, or 2 for a longer one. Casts count if PostgreSQL calls a
  function for them.
- Equal ones stay as written, but an equality goes behind the others.
- What reads no column comes first, then the conditions on each table alone,
  then the equality that joins two tables, then the rest, then `EXISTS` and `IN`
  with a subquery. A condition on one table that calls a user's function waits
  for the equality of the join.
- A condition of HAVING without aggregates is tested before the groups are made,
  unless there are several grouping sets.
- [Policies](roles.md#row-policies) come first, but for cheap conditions
  that can't tell anything about a hidden row.
- CHECK, WITH CHECK, FILTER, `CASE`, the WHEN of a trigger and the WHERE of COPY
  are tested as written.

Known differences: PostgreSQL also tests equalities that it derives, such as
`a = c` from `a = b AND b = c`. In a join, an error in a condition on one table
may not come up for a row without a partner. The order of the tables in a join
and the choice of an index can differ, and with them the first error. A comparison
with a literal NULL inside an OR still counts here; PostgreSQL drops it first. And a
constant part that fails, such as `1 / 0`, is an error in PostgreSQL even if no row
needs it.

[Locking SELECT](locks.md) locks sorted candidates before OFFSET and LIMIT.
LIMIT, OFFSET and window frame offsets can read the columns of outer queries,
as in `LATERAL (… LIMIT t.n)`, but not those of their own (42P10).
Other simple queries without grouping, windows or SRFs retain the direct projection
path and can stop a scan early. A comparison against a row-independent
expression can supply an index endpoint. Binding folds immutable operands
such as `md5('5')::uuid`. A stable operand such as `now() - interval '1 day'`
keeps the original expression for EXPLAIN. The value comes from the current
execution's plan. The complete predicate remains a scan recheck.
Operands that need more are computed when the read starts (`given.rs`):
`$1 + 1`, stable and immutable user functions, `CASE`, a subquery that reads
nothing around it, and in a correlated subquery the outer row's columns. They
serve indexes and partition pruning alike; one that fails is left to the row
that needs it. A `date`, `timestamp` or `timestamptz` key also serves a
comparison with another of these types. A constant false or NULL conjunct
reads nothing.
Clock reads that change per call, UUID generation and replication functions
are excluded from folding.

Expression keys match the bound expression tree without source positions.
For a partial index the planner requires every predicate conjunct in the
query. A weaker filter falls back to another index or a sequential scan.

A column of a sub-query in FROM, a view or a `WITH` query that nothing around
it reads is not computed, so it costs nothing and raises no error, as in
PostgreSQL (`query/unread.rs`). It is computed nevertheless where leaving it
out would show: a volatile function or a set-returning one, a key of
`DISTINCT` or of a set operation other than `UNION ALL`, and a `WITH` query
that is materialized.

A sequential scan decodes only the columns that the query reads anywhere:
output, filter, joins, grouping, sorting, aggregates and windows
(`Plan::columns_read`). The others are stepped over and stay NULL in memory.
It decodes all of them for a query with a sub-query in an expression, a
set-returning or user-defined aggregate function, a lateral item or a row
lock, for tables with row-level security, and for partitioned tables.
Rows that an index finds are decoded the same way.

The scan first decodes the columns of the WHERE clause alone and tests it, and
the rest only for rows that pass (`Txn::sift`). It stops doing so when more
than a quarter of the first 64 rows pass. A clause with a volatile or
user-defined function is tested on the whole row, once.
Many conditions, groups and aggregates are computed on [arrays of a column's
values](columns.md) instead of row by row.
[Several threads](parallel.md) read large tables and join them.

ORDER BY with a LIMIT keeps at most twice the rows asked for, plus a few
(`sorting.rs` `Top`): a row whose keys come after those of the last row kept is
dropped at once. The expressions of the output are still evaluated for every
row, as in PostgreSQL, so an error in one shows. WITH TIES, DISTINCT, window
functions and set-returning functions need all the rows.
[EXPLAIN](explain.md) uses the same path selection as execution.

`ctid = value`, `ctid IN (...)` and `ctid = ANY (array)` read only the rows at
those addresses, in every partition and child table (`Tid Scan` in EXPLAIN,
`access.rs` `addressed`). The value may be a parameter, a variable, a column of
the query around or a sub-query that runs once. An `OR` of several `ctid`s and
`ctid < value` read the whole table; PostgreSQL has an address scan for those.
FETCH FIRST or NEXT WITH TIES requires ORDER BY and extends the requested
page through the last peer group using all sort keys and NULL ordering.

## Aggregates and grouping

FILTER runs before the aggregate argument. DISTINCT uses the same canonical
value encoding as GROUP BY. Ordered aggregates sort their admitted inputs
at finalization. This includes JSON, array and string aggregation. Mode,
scalar percentiles and single-key hypothetical ranks consume the ordered
values directly. Integer and numeric dispersion reuse exact decimal sums
and squares. Floating statistics use corrected sums of products.

GROUPING SETS, ROLLUP and CUBE expand to a bounded list of alternatives.
Keys are bound after target expansion to resolve aliases and ordinals.
GROUP BY DISTINCT removes repeated sets after resolution. The map key
includes the grouping set number so real NULL values, omitted columns and
duplicate grouping sets stay separate. An expression that is a key of a set keeps
its value there even if a column in it is no key of that set; the column by
itself is NULL, also inside a correlated subquery. An empty set starts with one group,
even on empty input. GROUPING reads the omitted keys, with its last
argument in the low bit.

An SRF used as a grouping key expands before aggregate transition. Its
output slot is retained with the representative group row. Other target
SRFs expand during projection. An aggregate in a subquery whose arguments
read only an outer query belongs to that query, in whichever clause of the
subquery it stands. That query computes it and passes it down as a finished
value (`Lift` in bind.rs).

`sum` and `avg` of `interval` keep a running total by interval addition, and
`avg` divides it as `interval / n` does; `time` is taken as an interval, as
is the argument of `date_trunc(text, time)`. `any_value` returns the first
value that is not NULL in the order the rows arrive, or in its ORDER BY.

A parenthesised query after `IN`, `ANY`, `ALL`, `EXISTS` or as a value may
itself begin with parentheses, as in `((SELECT ..) UNION (SELECT ..))`.
`IN ((1), (2))` and `IN ((SELECT 1), 2)` stay lists. The parser looks past
at most 64 opening parentheses to tell them apart.

## Windows

A window call binds its partition and order expressions separately from
the final sort. A named window may inherit an earlier definition. The
executor sorts by partition and ordering keys and builds a vector of peer
group boundaries for each partition. ROWS counts physical rows, GROUPS
counts peer groups, and RANGE finds numeric or temporal bounds by binary
search. The default frame ends after the current peer group.

EXCLUDE can split a frame into three disjoint spans. First, last and nth
value locate a row by span lengths. Lag and lead use partition positions.
Aggregates reuse their ordinary transition functions. Prefixes extend one
running state. Identical frames reuse the previous answer. Wide moving
frames with mergeable states combine a tree of 32-row blocks, scanning
the two partial blocks directly. Collections still have to construct the
individual output values and can require quadratic total output space.
Sorting and intermediate results reside in memory, within the limits of
[Memory](#memory).

## CTEs and FROM

CTE identifiers use definition positions to distinguish shadowed names.
Each invocation of the enclosing query owns its cache. MATERIALIZED uses
this shared result. Simple repeatable NOT MATERIALIZED projections may run
separately at each use.

Recursive UNION evaluates a seed, exposes only the current working table
to the recursive term, and iterates until the next table is empty. UNION
deduplicates across all iterations. UNION ALL preserves duplicates. SEARCH
and CYCLE track ancestry per parent. A cycle-closing row is emitted once
and never expanded. Each iteration checks cancellation and charges the
retained rows against an estimated 128 MiB budget. A direct, unsorted
LIMIT can stop the iteration early.

A top-level WITH may contain INSERT, UPDATE, DELETE or MERGE and feed another
write or SELECT (`changes.rs`). The whole statement is checked first. Then the
queries that the body reads run, then the body, then the other writers from
the last to the first; a SELECT that nothing reads doesn't run. RETURNING
supplies typed rows even when used more than once. Every part reads the tables
as they were before the statement: a table is copied before it is written, but
only if a later part reads it. Foreign keys, deferred uniqueness and AFTER
triggers follow at the end of the whole statement (`settle.rs`), and one
statement trigger call covers all writes of the same kind in a table.
[Which of two writes of one row wins](dml.md#rows-written-twice) is as in
PostgreSQL. A query of the WITH may be recursive, also before a write (not
before MERGE, as in PostgreSQL). A write that calls itself is unsupported.

A lateral subquery or table function receives the preceding row as its
outer scope. LEFT JOIN pads an empty or filtered result with NULLs.
ROWS FROM and multiple target SRFs zip by position, padding shorter sets.
WITH ORDINALITY numbers the zipped result from one.

A subquery that reads no outer column runs once per statement. One that
equates a column of its own with an outer value, as in `EXISTS (SELECT 1
FROM b WHERE b.aid = a.id)`, uses an index on that column for up to 1,000 outer
rows. If an index answers the whole WHERE and has the order of an `ORDER BY` with
a LIMIT of 32 or less and no OFFSET, as in `WHERE k = a.k AND day <= a.day ORDER
BY day DESC LIMIT 1`, and one of the first keys has more than 32 rows, each outer
row reads its first rows there, however many outer rows there are
(`correlated.rs` `leads`). Without an index, or after that, it reads its tables once more: the rows
that pass its own conditions are kept by the equated values, and the subquery
runs over those that match. An EXISTS or NOT EXISTS that asks its rows for
nothing but such equalities, besides conditions on one side alone, doesn't run
for them at all: only the values are kept (`correlated.rs` `Known`). Whole
numbers of different sizes are equated like those of one size. This covers EXISTS, IN,
scalar, ARRAY and LATERAL subqueries over tables, views and CTEs. A subquery
whose WHERE calls a volatile or user-defined function, that locks rows, or
whose rows need more than 128 MB is still read for every outer row.

What a scalar, EXISTS, IN, ANY or ARRAY subquery answers is kept for the
statement by the values of all outer columns and outer aggregates that it reads,
at any depth, so it runs once for each different question and not for each row
(`query/answers.rs`). Values that are equal but can be told apart, such as `1.0`
and `1.00` or `'a'` and `'A'` in `citext`, are different questions, and NULL is
one of its own. An error isn't kept, and nothing is asked before a row needs it.
A subquery runs for every row as before if it

- calls a user-defined or volatile function, or one that tells the state of the
  server, or reads a system view, a sequence, `TABLESAMPLE` or `WITH RECURSIVE`,
- locks rows, or reads what its own statement changes, such as a transition table,
- reads a row-level policy that does one of these, or
- comes after `set_config` in the same statement.

LATERAL subqueries aren't kept either. The answers of one subquery take
at most 128 MB, after which it starts over, and a statement stops keeping them
when fewer than one in 64 of some 32,000 questions came up again. After 4,096
questions without a repeat it keeps only one answer in 16 until there is one.

If the subquery only computes totals, and only equalities tie it to the outer
row, as in `n > (SELECT avg(n) FROM b WHERE b.k = a.k)`, all answers are found
by reading its tables once and grouping by the equated columns
(`query/groups.rs`). This is for `count`, `sum` and `avg` of whole numbers and
`numeric`, `min` and `max` of whole numbers, dates and timestamps, `bool_and`,
`bool_or`, and the variance functions. With an index on the column, the
first 1,000 questions use that, and longer if none of them came up twice. If a
group gives an error, or the groups need more than 128 MB, the subquery runs for
each question instead, so the error only shows if a row asks for that group.

A join whose ON has such a subquery is still matched by hash on its other
equalities. If the subquery could do something, ON is tested for every
pair of rows.

`x IN (…)`, `x = ANY (array)` and their negations over constants or parameters
are the same thing here (`in_list.rs`). An index on `x` serves both, and they
prune partitions. With nine items or more, and a type whose values compare byte
by byte once normalized, the items become a set the first time a row needs them,
so a scan costs one lookup per row and not one comparison per item. The same
holds for an array from a sub-query that reads nothing around it, as in
`x = ANY (ARRAY(SELECT …))`: it runs once, when a row first needs it, and
always as a scan of `x`'s table, since planning never runs a query.

A prepared `SELECT` of columns `WHERE x IN ($1, $2)` or `x = ANY ($1)`, where
`x` is a whole number with a unique index of its own, needs no plan at all from its
second execution on (`List` in `query/point.rs`). Up to 1,024 keys are looked up
128 at a time in the newest image. The rows come in the same order as from the
usual way, up to 256 as they are stored.

Tables in a FROM list are joined in the written order, with one exception: with
three or more and no LATERAL among them, `join.rs` `linked` takes the next table
that an equality in WHERE links to those already joined. `FROM a, b, c WHERE
a.x = c.x AND c.y = b.y` thus never pairs all rows of `a` and `b`.

Large tables may be joined in another order, also those of explicit JOINs
(`join/order.rs`). That takes two to six stored tables without children, one of
them with 20,000 rows or more, and only inner joins with plain comparisons in ON.
The order is chosen when the query runs, from the size of the tables, their
indexes and what each condition leaves. No statistics of ANALYZE are used:
an index is asked how many entries a condition has, up to a 32nd of the table,
and otherwise 64 rows spread over the table are tested (`join/samples.rs`). A few
keys of an index tell how many rows a key has. The new order replaces the
written one if it promises to save a quarter of the work in a query that groups
or sorts all the rows, and four fifths in any other. Groups, equal sort keys, and
rows without an `ORDER BY` may then follow each other differently.
[EXPLAIN](explain.md#joins) shows the order chosen.

A condition on one table also holds for what is joined to it by an equality: with
`a.site = 1 AND b.site = a.site`, `b` is read by `site = 1` too
(`join/implied.rs`).

Equalities on the first columns of an index, with columns of the other table or
with constants, look each left row up in it, with all of those columns
(`access::led`): a unique index with a value for each
column is best, then the index with the most columns. If the lookups have given
more rows than the table has, because the column has few values, the rest of the
left rows go on with one read of the table (`Step::look_up`). They do so after a
sixteenth of that many if the query needs all rows, the table has 20,000 or more
and both the rows found so far and a sample say that at least as many as the
table has are still to come. With at
least 1,000 left rows, and no more than four times as many in the table, the
table is read once and its keys are hashed instead (`Step::hashes`). Both
give the rows in the same order. EXPLAIN shows what follows from the size of the
tables; a run counts the left rows that it has.

For an inner join whose right table has 20,000 rows or more, at least four
times as many as come from the left, the left rows are held instead and the
right table is read past them (`Flow::turned`), unless few enough are left to
look each up in the index. The rows then come in the right table's order.

Rows of the last join go straight on to grouping, sorting or the output, and a
LIMIT without ORDER BY ends it early (`join.rs` `Pairing`, `Emit`). When the
first table is a stored one, its rows aren't collected either: the right side
is hashed after the first 1,000 of them, and the rest is joined as it is read
(`Flow`). Further joins take each row from the one before (`Stage`), as long
as hashing suits them by the rule above, for the size of the first table. In a
FROM list that has to be so for all of them; otherwise, and before a join that
looks its rows up, the joined rows are collected. A query that calls a
user-defined function or writes large objects collects them before going on,
because such a function may write while the tables are still being read.
UPDATE … FROM, DELETE … USING and MERGE always collect.

`UPDATE … FROM` and `DELETE … USING` join their other tables first
(`join/target.rs`). If these give few rows beside the target's, each looks its
rows of the target up in an index. Otherwise the target is read once.
If the target's own conditions find few rows by an index, these come first, and
the rows of a single other table are looked up by its unique key.

`ORDER BY … LIMIT` over a join, or over a table of 20,000 rows or more, follows an
index that has the order or begins with it (`join/sooner.rs`). The first 32 rows or
more go through the joins and conditions, then four times as many, until the rows
that are found surely come before all others. If that takes more than a quarter of
the work that the ordinary way is expected to be, that way is taken after all. So a
condition that hardly any row passes costs a little more, and the others
no longer read whole tables. Serializable transactions and partitioned tables sort
all rows as before.

`min(x)` and `max(x)` of a table, or of the rows with one value of the columns
before `x` in an index, read the ends of that index (`query/ends.rs`).

Conditions on a query in FROM, or on a WITH query that is read in one place and
isn't `MATERIALIZED`, are tested in that query (`query/sift.rs`): in all arms of a
`UNION`, below `GROUP BY` and `DISTINCT` for their columns, and below window
functions for the columns that every `PARTITION BY` has. They are never moved
below a `LIMIT`. If up to 10,000 rows are joined to a grouped query by such a
column, it only makes the groups that these rows ask for (`Step::keys`).

Of `$1 IS NULL OR k = $1`, by which applications make a filter optional, the
alternatives that are false for this run are left out before a way is chosen
(`given.rs` `left`), so an index on `k` is used. An index with a predicate on one
column is used if the condition implies it: `status = 'open'` implies
`status <> 'done'`, and `n > 10` implies `n > 5` (`index.rs` `follows`).
`(a, b) IN ((1, 2), (3, 4))`, and the same with a sub-query that finds few
rows, looks each row up in an index on both columns.

An index isn't used for a value that more than a third of a table of 20,000 rows or
more has, as 64 rows spread over it tell (`samples.rs` `common`), if all rows are
needed: several threads read the table sooner. Partial indexes and whole unique keys
aren't asked about.

How large a table is decides about most of this. An image in memory knows it. A server
that has just started has none yet, nor has one whose database is larger than
`RATTLEDB_SNAPSHOT_BYTES`. There the size of the table's file and the rows on four of its
pages tell, which a session keeps until the file is twice or half as large
(`samples.rs` `size`). `SERIALIZABLE` transactions don't estimate it, and they don't follow
an index for `ORDER BY ... LIMIT` over a join either, as each row that they look at
would count as read.
Terms of ON that read one side only leave out its rows before any are paired
(`Step::one_sided`), on the right side only for inner and LEFT joins.

Conditions in WHERE that always give the same value are applied as soon as their
columns are there (`join.rs` `narrowed`). A row for which one fails is kept: a
later join may still drop it, and otherwise the whole WHERE reports the error.
For `a LEFT JOIN b … WHERE a.id = 5` that is before the join, with an index of
`a` if one fits. A later RIGHT or FULL JOIN puts them off, since it can turn the
columns to NULL. The whole WHERE is still applied at the end.

## SELECT INTO

`SELECT ... INTO [TEMP | UNLOGGED] [TABLE] t ...` is `CREATE TABLE t AS SELECT`
and reports `SELECT n`. INTO belongs to the first SELECT of the statement's own
query: subqueries, CTE bodies, INSERT ... SELECT, cursors and views refuse it.

## System columns

`ctid` (`tid`), `xmin` and `xmax` (`xid`), `cmin` and `cmax` (`cid`) can be read
beside `tableoid` in expressions and RETURNING. `*` omits them, and no table
may name a column after one. A statement that names none of them does not
read or carry them.

- `xmin` is the 32-bit id of the transaction that last wrote the row, so it
  changes with every committed update. All writes of one transaction share it,
  savepoints included. Rows written before row format two report 2.
- `ctid` is the row's page and line. It can change on UPDATE, but an update in
  place keeps it, where PostgreSQL always makes a new one.
- `xmax` is 0, except for the writer's id in DELETE RETURNING and in the
  RETURNING of ON CONFLICT DO UPDATE, so `xmax = 0` still marks an insert.
  `cmin` and `cmax` are 0.
- A concurrent writer's row has no address until commit: a statement that
  names `ctid` then reruns on the serialized path.
- Catalog rows are numbered as they are read and report `xmin` 2.

## Qualified names

A column reference may name its relation as `t.c`, `schema.t.c` or
`rattledb.schema.t.c`, and `schema.t.*` or `rattledb.schema.t.*` expand a
relation, as in PostgreSQL. The parser joins the qualifier parts with NUL
into the column's `table` string; the binder (`bind.rs` `qualifier`)
checks the catalog part and matches the rest against FROM entries in
`join.rs` `Scope`. An entry with an alias answers only to the alias; an
unaliased relation answers to its name and to `schema.name`. Two unaliased
relations with the same name in different schemas may both appear in one
FROM; an unqualified reference to that name is then 42P09 ambiguous.
Errors follow PostgreSQL 17: a qualifier naming no FROM entry is 42P01
`missing FROM-clause entry`, or, when an entry exists at some level but is
out of reach, `invalid reference to FROM-clause entry` (errorMissingRTE)
with the HINT `Perhaps you meant to reference the table alias` if the
entry's alias is visible, else the DETAIL `There is an entry for table
...` plus the LATERAL HINT when LATERAL would reach it; a database other than the current one is 0A000
`cross-database references are not implemented`, and five or more parts
are 42601 `improper qualified name (too many dotted names)`. There is no
`table.column.field` fallback for composite columns, as in PostgreSQL.

A name that is no column at any level but names a FROM entry is that
entry's whole row (`SELECT t`, `count(t.*)`, `to_json(s)`); `t.*` as a
function argument means the same, and inside `ROW(...)` it expands. A table
or view gives its row type, so `pg_typeof(t)` is `t`; a subquery, CTE,
VALUES or join alias gives `record`; a function with one scalar column
gives that scalar. `pg_typeof` of a value with a domain names the domain, also
through a sub-query, a view, `COALESCE`, `CASE`, `GREATEST` and a field. The unmatched side of an outer join gives NULL, not a
row of NULLs. System and dropped columns are left out. `(t).col` and
`(t).*` read it back, and so does `col(t)` if no function has that name and
takes the row. The functional form `t.col_function` is not supported.

Stored views keep their source text and bind relations by OID. A relation
renamed or moved since is read with its original name as an alias, and
qualified references to it (matched by schema and name) name that alias.
Two unaliased relations sharing a name (`FROM public.t, s.t`) cannot both
take one, so their qualified references are rewritten to the current
schema and name instead. Either way the view survives renames as in
PostgreSQL. Functional dependence on a primary key (selecting other
columns of a table grouped by its key) is tracked per FROM entry, so such
twins keep separate keys.

`OPERATOR(op)` and `OPERATOR(pg_catalog.op)` mean the built-in operator and
keep the precedence of other operators; a comparison operator written this
way may be followed by ANY, SOME or ALL (`relkind OPERATOR(pg_catalog.=)
ANY (array[...])`, as pg_dump and psql send).

## Cursors

`DECLARE name [BINARY] [ASENSITIVE | INSENSITIVE] [[NO] SCROLL] CURSOR [WITH |
WITHOUT HOLD] FOR query`, `FETCH` and `MOVE` with every direction, `CLOSE
name | ALL` and the `pg_cursors` view behave as in PostgreSQL 17.

A cursor without HOLD ends with its transaction, and outside a transaction
block DECLARE gives 25P01. A cursor WITH HOLD survives COMMIT. ROLLBACK drops
what the transaction declared, and ROLLBACK TO what was declared after the
savepoint; a closed cursor stays closed and positions are not undone. CLOSE
ALL and DISCARD ALL close all.

DECLARE runs the whole query and keeps the result in the session until the
cursor closes, so the rows are those of DECLARE's snapshot. Consequences:

- The whole result is in memory, within the limits of [Memory](#memory), until
  the cursor closes. `work_mem` does not apply.
- An error in any row (`1/(a-1)`) is reported by DECLARE, not by the FETCH
  that would reach it. Volatile functions have all run by then.
- `FOR UPDATE` and `FOR SHARE` lock every row at DECLARE, not as it is
  fetched.

DECLARE after a write in the same transaction holds up no other writer. Only a
cursor whose query itself shows the `ctid` of a row that the transaction changed
[does](compat.md#cursors).

Without SCROLL or NO SCROLL, PostgreSQL allows backward fetches when its plan
can run backwards. rattleDB decides from the query's shape: an ORDER BY can,
and so can a plain read of one table, view, subquery or VALUES list. Joins,
grouping, aggregates, DISTINCT, window functions, set-returning target lists,
EXISTS and IN subqueries, set operations other than UNION ALL, and locking
clauses can't. PostgreSQL's answer also depends on the plan it picks (an
unsorted join can come out either way), so declare SCROLL to rely on it.

### WHERE CURRENT OF

The cursor of a simple query also keeps each row's table and tid, and
`UPDATE` or `DELETE ... WHERE CURRENT OF` compares `tableoid` and `ctid` with
them. Without `FOR UPDATE` the query reads one table, has no grouping,
DISTINCT, aggregates, window or set functions, and orders, if at all, by a
prefix of an index. With it, the named tables of a join are remembered. The
errors are PostgreSQL's. A cursor over a view is not updatable, and PostgreSQL
may refuse or accept an `ORDER BY` query differently, as its plan decides.

The cursor also keeps the snapshot its rows come from, until the transaction
ends. If another transaction has changed the row since, the statement finds it
by its identity, wherever its new version is, as in PostgreSQL: under READ
COMMITTED it changes the newest version, or nothing (`UPDATE 0`) if the row was
deleted, whatever has its place now. Under REPEATABLE READ both give 40001.

If the transaction itself has changed the row since, the statement changes the
row's newest version, and nothing if it has deleted it. That holds however often
it has changed, also if the row has moved to another page or another row has its
old place, and after a ROLLBACK TO a savepoint. A transaction that goes to the
[serialized path](locks.md#what-runs-privately) in the middle writes its rows
into the table then. From there on the store notes where the rows of tables with
such cursors go (`store/trail.rs`), and forgets it with the transaction.

## Memory

PostgreSQL spills large sorts and hashes to disk. rattleDB keeps them in
memory and limits them, so that one statement can't use up the machine and
take every session down with it. A statement over a limit fails with `53200`
"out of memory" and a DETAIL that names the limit. It fails like any other
statement: its transaction is aborted and the other sessions go on.

`RATTLEDB_QUERY_MEMORY` is the limit in bytes for all statements of the server
together. The default is half of the machine's memory, or of the container's
limit if that is lower. No statement gets more than three quarters of it. When the
total is reached, statements that hold less than 16 MB still run.

The count is an estimate from the sizes of the values, for the rows that a
statement keeps: rows of joins that have to wait, results, sorts, groups and what
their aggregates collect, keys of joins, DISTINCT and set operations, windows,
subquery and CTE results and the answers kept of correlated subqueries, rows that a write keeps for triggers, RETURNING or
its own second pass, the rows of PL/pgSQL's query loops and `RETURN NEXT`, and
open cursors. A statement that runs a subquery or a function for every row
counts what that holds only while it runs.

A text of 64 kB or more that turns into many small parts, such as `jsonb`, an
array or a multirange, is weighed before it is read, in a parameter and in COPY FROM
too: its parts can take forty times the memory of the text. So is the binary
form of a parameter, and a query text of 1 MB or more, by its commas: a row of
`VALUES` takes some 3 kB while it is planned.

Large values (64 kB or more) that an expression holds together, as arguments of
one call or in one row, count until the call or the row is done, and so do what
`array_fill`, `repeat`, `lpad`, `format`, `replace` and others make of them. The
notices of a statement count until it ends, for they are sent then.

Not counted: the rows that a transaction has written and not yet committed,
settings that a session made with `set_config`, `jsonb` arguments of a call,
PL/pgSQL variables, the state of a user-defined aggregate, the rows of a table
while a join reads it from storage, and a result while it is sent to a slow
client. `work_mem` does not apply. The rows of a `generate_series` that stands
alone in FROM, and of set-returning functions in a select list, are made one by
one as the query reads them, so a long series needs no memory; any other
function in FROM holds its rows. `WITH RECURSIVE` also has its own limit of
128 MB, with the error "recursive query exceeded working memory limit".

## TABLESAMPLE

`t TABLESAMPLE BERNOULLI (percent) | SYSTEM (percent) [REPEATABLE (seed)]`
reads a part of a table, materialized view or partitioned table. A row's
fate is a hash of the seed, the table and the row's place: BERNOULLI hashes
each row, SYSTEM each heap page, so it keeps whole pages. The same seed gives
the same rows while the table doesn't change. Without REPEATABLE each
statement takes another seed. The rows chosen differ from PostgreSQL's.
The scan is sequential and `EXPLAIN` shows it as `Sample Scan`.

## Limits

- Query nesting, expression height, set-operation height, and CTE count
  are bounded by the parser. Grouping expansion allows up to 4096 sets
  and 512 input keys. Inline VALUES uses a bounded UNION ALL tree.
- Recursive planning covers a direct self-reference in the right arm of
  UNION. Mutual recursion is outside this subset.
- SEARCH and CYCLE compare typed record fields and paths. General
  composite operations remain limited. Record, record array and regtype
  results support text output only.
- Multi-column hypothetical ranks, arrays of percentile fractions and
  interval interpolation are outside the current ordered-set support.
- Top-level SRFs return a single column. Nested SRF levels and record
  expansion in the SELECT list still need separate projection stages.
- Floating moment merges can differ in rounding from sequential evaluation.

## Checks

The PostgreSQL 17.11 fixtures are in
[query_aggregate.sql](../tests/e2e/cases/query_aggregate.sql),
[query_window.sql](../tests/e2e/cases/query_window.sql) and
[query_sources.sql](../tests/e2e/cases/query_sources.sql).
[protocol.py](../tests/e2e/protocol.py) covers extended query descriptions,
binding and execution, plus function hints and array details.
[cancel.py](../tests/clients/cancel.py) cancels an unbounded UNION ALL and
checks the same connection remains usable.

Use scalar reductions to include all input rows in timing runs without
sending a million text rows over the wire.

```sql
SELECT count(DISTINCT x) FROM generate_series(1,1000000) x;
SELECT max(r) FROM (SELECT row_number() OVER (PARTITION BY x%100 ORDER BY x) AS r
  FROM generate_series(1,1000000) x) t;
SELECT max(s) FROM (SELECT sum(x) OVER (ORDER BY x ROWS UNBOUNDED PRECEDING) AS s
  FROM generate_series(1,1000000) x) t;
SELECT x%100,count(*) FROM generate_series(1,1000000) x GROUP BY ROLLUP(x%100);
WITH RECURSIVE q(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM q WHERE x<100000)
  SELECT count(*) FROM q;
```

### Stored expression and partial index lookups

Run [stored.py](../tests/crash/stored.py) from a WSL build copy with
TEST_TMPDIR and RATTLEDB_PORT set. It loads a million rows into a fresh
durable database, builds both unique indexes, checks both plans and
compares results with and without the partial predicate. The client
times 100 simple queries per index after one warm-up. On this shared
WSL host the median round trips were 0.360 ms and 0.340 ms respectively.

    SELECT id FROM million WHERE lower(email)='user765432';
    Index Scan using folded_email on million
      Index Cond: (lower(email) = 'user765432'::text)

    SELECT id FROM million WHERE email='User765432' AND deleted_at IS NULL;
    Index Scan using live_email on million
      Index Cond: (email = 'User765432'::text)

### Local measurements

One run against a fresh durable rattleDB in WSL, from a Windows simple-query
client. Times include result transfer. The two window queries reduce the
output with max as shown above.

| Query | Input rows | Result | Seconds |
|---|---:|---|---:|
| Count distinct | 1,000,000 | 1,000,000 | 0.314 |
| Partitioned row number | 1,000,000 | 10,000 | 2.248 |
| Running sum | 1,000,000 | 500,000,500,000 | 0.826 |
| Rollup | 1,000,000 | 101 groups | 0.425 |
| Recursive UNION ALL | 100,000 | 100,000 | 0.099 |

Stock pgbench 17.11 used fresh durable databases, scale 1, simple queries,
four clients and 500 transactions per client. All six runs completed 2,000
transactions each without failures. TPS excludes initial connection time.

| Run order | w7-types TPS | w8-query TPS |
|---|---:|---:|
| Parent first | 49.17 | 37.16 |
| Query first | 45.92 | 37.13 |
| Simultaneous, seed 42 | 30.72 | 30.90 |

The simultaneous pair shared the host and disk. Linux process CPU deltas
during pgbench were 4.39 s and 4.28 s respectively. The standalone decrease
of 19% to 24% remains unexplained. The simultaneous run cannot establish
standalone throughput parity.
