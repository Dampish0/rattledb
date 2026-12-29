# EXPLAIN

    EXPLAIN [ANALYZE] [VERBOSE] statement
    EXPLAIN (option [value], ...) statement

The statement is a query, `VALUES`, `INSERT`, `UPDATE`, `DELETE`, `MERGE`,
`EXECUTE`, `DECLARE CURSOR`, `CREATE TABLE AS`, `SELECT INTO` or
`CREATE MATERIALIZED VIEW ... AS`. The plan comes from the same path
selection as execution. How index paths print is in
[indexes.md](indexes.md#explain).

## Options

| Option | Effect |
|---|---|
| `ANALYZE` | Runs the statement, with all its effects, and reports rows and time |
| `TIMING` | With `ANALYZE`: times on the plan (on unless turned off) |
| `SUMMARY` | `Planning Time`, and with `ANALYZE` `Execution Time` (on with `ANALYZE`) |
| `FORMAT` | `TEXT`, `JSON`, `XML` or `YAML` |
| `GENERIC_PLAN` | Plans a statement that has `$1` parameters without values |
| `COSTS`, `VERBOSE`, `BUFFERS`, `SETTINGS`, `WAL`, `MEMORY`, `SERIALIZE` | Checked, but add nothing |

Unknown options, bad values and combinations that make no sense fail with
PostgreSQL's messages and SQLSTATEs.

The three structured formats return one row with PostgreSQL's field names in
its order. The column's type is `json`, `xml` (OID 142) or `text`.

`EXPLAIN EXECUTE` plans the prepared statement for the given values and shows
them in the conditions.

`EXPLAIN ANALYZE` needs the rights, locks and transaction mode of the
statement it runs: in a read-only transaction a change fails with 25006. A
query under `ANALYZE` stays on the concurrent read path.

A set operation shows `Append` with the plan of every arm below it, under
`HashAggregate` (UNION) or `HashSetOp Intersect|Except`; EXPLAIN ANALYZE adds
the rows of each arm. There are no `Subquery Scan` nodes around the arms, and
arms have no times.

## Joins

The plan of a join is made by the functions that a run asks (`join.rs`
`arrangement`, `Joint`, `chains`; `join/shown.rs` only writes it down), so it
shows the order in which the tables are joined, how each is read, and what is
tested where:

| Node | What runs |
|---|---|
| `Hash Join`, `Hash Left Join`, ... with `Hash Cond` | The table under `Hash` is read once into a hash table, and each row of the other looks its key up |
| `Nested Loop` over an `Index Scan` whose `Index Cond` names the other table | Each row looks its key up in the index |
| `Nested Loop` over `Materialize` | The rows of the second table are kept and compared with each row |
| `Join Filter` | Conditions that a pair of rows has to pass |
| `Filter` of a join | Conditions of WHERE on the result of an outer join |

A run decides some of this from rows that it has already found: a table whose
rows are looked up in an index may be hashed instead if many rows come to it,
or if the index has given more rows than the table has.
EXPLAIN runs nothing, so it says what follows from the size of the tables at the
start.

- `ORDER BY ... LIMIT` that follows an index shows `Incremental Sort` with its
  `Presorted Key` if the index has only the first of the sort keys. If too few of
  the first rows pass the conditions, a run gives up after a part of the work and
  sorts all rows. The plan doesn't show that.
- Conditions that are moved into a query in FROM are shown where they are tested.
  Which groups of a query are made because the rows joined to it ask for them is
  only known when it runs: the plan shows the `HashAggregate` over all rows.
- `min` and `max` that read the end of an index show as `Result` with an `InitPlan`,
  as in PostgreSQL.

## Differences from PostgreSQL

- There are no cost estimates. Every plan prints as with `COSTS OFF`.
- `ANALYZE` counts rows and time for the whole statement, on the top node.
  The nodes below it, `Rows Removed by Filter`, sort and hash memory, buffers
  and trigger times are not reported. The two times of the top node are equal,
  because a result is complete before its first row is sent.
- `EXPLAIN ANALYZE` of `CREATE TABLE AS`, `SELECT INTO` and
  `CREATE MATERIALIZED VIEW` fails with 0A000, and so does `EXPLAIN` of a
  query with a data-changing `WITH`.
- There are no merge joins and no `Memoize`, and a btree index is never read as a
  bitmap, so a join with an index often is a nested loop where PostgreSQL picks
  another way.
- `Group Key`, `LockRows`, `SubPlan`s and the plan of a `WITH` query are not
  shown, and a sub-query in a condition prints as `(expression)`.
- Constants print without a cast if they aren't text: `2024-02-01` instead of
  `'2024-02-01'::date`.
- A WHERE whose top level holds a constant false or NULL shows `Result` with
  `One-Time Filter: false`, as PostgreSQL does. No subquery runs to print a plan.
