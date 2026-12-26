# Columns as arrays

A query that filters, groups or adds up the rows of a table reads a few of
its columns, and does the same thing with every value. It therefore works on
arrays, each with the values of one column in up to 128 rows, instead of on
rows (`crates/columns`). The answers are the same either way, errors
included; only the time differs.

## Where the arrays come from

Tables are stored by rows, and an image of the committed rows is in memory in
leaves of up to 128 rows ([MVCC](mvcc.md)). The first query that needs a column of
a leaf makes its array from the rows (`crates/store/src/batch.rs`) and leaves it
with the leaf for the next one. A published leaf never changes: a writer makes
a new one, without arrays, so no array is ever out of date, and an update costs
the arrays of the leaves that it touches.

The arrays count as part of the image. They are dropped together with the
leaf's rows when memory is needed for something else, and no more are kept
once the image takes a quarter of its share.

An array holds one of these, and which rows are NULL:

| Array | Types |
|---|---|
| 64-bit integers | `smallint`, `integer`, `bigint`, `boolean`, `date`, `time`, `timestamp`, `timestamptz` |
| 64-bit integers with one common scale | `numeric` |
| floating-point numbers | `double precision` |
| the different texts, and which one each row has | `text`, `varchar`, `char(n)` |

There is none for other types, and none for a `numeric` column in a leaf whose
values have different scales, more than 16 places behind the point, or don't
fit into 64 bits without the point.

## Conditions

`crates/engine/src/by_column.rs` tests these on arrays, for scans and for the
tables of a join:

- a column compared with a constant or a parameter by `=`, `<>`, `<`, `<=`, `>`, `>=` or `BETWEEN`
- `IN`, `= ANY(array)` and `NOT IN` with constants
- `IS NULL`, `IS NOT NULL`, a boolean column and its negation
- any condition on one text column alone that isn't volatile and calls no
  function that a user wrote, such as `LIKE`: it is evaluated once for each different text
- two of these with `OR`

Only the rows that pass are decoded. A condition that isn't in the list, or
that fails with an error for some text, is tested on the rows that the others leave.

## Groups and aggregates

`crates/engine/src/query/vector.rs` computes a query from arrays alone if

- it reads one stored table that has no policy for the user and at least about 500 rows,
- all of its conditions are in the list above,
- it groups by columns that have arrays (not `double precision`), without `ROLLUP`, `CUBE` or several grouping sets, or not at all,
- its aggregates are `count`, `sum`, `avg`, `min`, `max`, `bool_and` and `bool_or`, without `DISTINCT`, `FILTER` or `ORDER BY`, and
- their arguments are columns or, for numbers, sums, differences and products of columns and constants.

`HAVING`, window functions, sorting and the output work on the groups as usual.

Integers and `numeric` are added up exactly, floating-point numbers in the
order of the rows. If a leaf has something that no array holds, or a product
doesn't fit into 64 bits, its rows are read one by one, and an error then is that of the
first row that causes it. After several such leaves the rest of the table is read that way.

[Several threads](parallel.md) share the leaves of a large table.
