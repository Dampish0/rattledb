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
| 64-bit integers with one common scale, and how many places each shows if that differs | `numeric` |
| floating-point numbers | `double precision` |
| the different texts, and which one each row has | `text`, `varchar`, `char(n)` |

For `length(c)` and `octet_length(c)` of a text column there are arrays of
lengths, which come from the rows without [unpacking](store.md#packed-values) long texts.

There is none for other types, and none for a `numeric` column in a leaf that
has a value with more than 16 places behind the point, or one that doesn't fit
into 64 bits without the point.

## Packed arrays

128 leaves that follow each other are a twig. Its columns are packed into one
strip each (`crates/columns/src/packed.rs`, `crates/store/src/leaves/strips.rs`).
As long as a quarter of the budget is free, the first query leaves its arrays
with the leaves, and the next one packs them, after which the leaves let go of
theirs. When memory is short, the first query that reads all rows packs them
straight from the rows (see [below](#when-memory-is-short)):

- Numbers become their distance from the least one in the twig, in one, two, three or four bytes, or stay as they are if that takes more. Of three bytes, the upper ones lie apart from the lowest, which a comparison needs only for rows that the upper ones leave open.
- Texts become places in a list of the different ones, which all twigs share as long as few new texts come up. If more than half of the rows (and more than 64) have a text of their own, the leaves keep their arrays.
- Each block of up to 32 leaves, about 3000 to 4000 rows, has its least and greatest number, their sum and how many there are. A condition that these answer looks at no row of the block.
- For texts from the list, the twig also has how many rows have each of them, if a text has at least four rows on average. That takes two bytes for each text of the list.

A query then takes a block at a time. Conditions compare up to 64 packed numbers
at once and leave one bit for each row (`crates/columns/src/bits.rs`). A
condition on a text is answered once for each text of the list. Only for the rows
that are left, if they are at most a third, or else for all, are the numbers
that the rest of the query needs unpacked. If a block has something
that arrays can't tell, its leaves are looked at one by one, and only the rows
of the leaf that has it are read as rows.

What was counted when the rows were packed can answer a query without them
(`crates/engine/src/query/vector/direct.rs`):

- `count`, `sum`, `avg`, `min` and `max` of columns of numbers and dates, without conditions and groups, read only these totals of the twigs.
- `count(*)` with one condition on a text column, or for each text of a column, adds up how many rows have each text.
- A twig in which no row can pass a comparison of a number or a date with a constant is left out.

This holds for twigs whose leaves are all as they were when they were packed. In a
twig that was changed, the blocks without a changed leaf still have their totals, and
only the other rows are read. A transaction that changed rows itself reads its
own leaves, too.

A packed array knows which leaves it was made from. A changed leaf is another
one, so it no longer takes part, and the query makes that leaf's own
arrays. Once queries have read 16 leaves in this way, and 8 more for each
packed column, the twig is packed anew. What the old arrays have of unchanged
leaves goes into the new ones, so only the changed rows are read. The versions of
a twig share the place for its packed arrays, so a query packs them for all
others, and nobody packs the same twig twice: who has old ones uses them
meanwhile, and who has none waits for the few milliseconds. After 1024 changes
without a query they go.

### When memory is short

If less than a quarter of the budget is free, leaves keep no arrays, and rows
are mostly in the [scratch file](mvcc.md#budget-and-reclamation). Reading and
decoding them again is then nearly all that a query over a whole table costs. So
the first query packs its columns, from rows that it reads without bringing
them back into memory, and the arrays stay when the rows are gone.

They have a share of the budget of their own, an eighth. Beyond that, those
that nobody used lately go to a file beside the scratch file and are read
back by the next query, which takes about a hundredth of the time that the rows
take: a column has 1 to 8 bytes for each row, a row in the file 90 and more. The
sums, counts and least and greatest numbers stay in memory, so a query that
needs only these reads nothing. Lists of texts go when no packed array in memory
uses them. Without room in the file, arrays are dropped and made again.

A query that may stop early, such as one with `LIMIT` and no sorting, doesn't
pack the first twig that it reads. A column whose texts are nearly all
different isn't packed, so each query reads its rows as before.

## Conditions

`crates/engine/src/by_column.rs` tests these on arrays, for scans and for the
tables of a join:

- a column compared with a constant, a parameter or a sub-query that gives one value and doesn't depend on the row, by `=`, `<>`, `<`, `<=`, `>`, `>=` or `BETWEEN`
- `IN`, `= ANY(array)` and `NOT IN` with constants
- `LIKE`, `ILIKE` and their negations on a text column, with a constant pattern that has no `_`: the pieces between
  the `%` are searched for in all texts of an array at once (`crates/regex/src/like.rs`)
- `IS NULL`, `IS NOT NULL`, a boolean column and its negation
- any condition on one text column alone that isn't volatile and calls no
  function that a user wrote, such as `name ~ 'x'` or `LIKE` with a `_`: it is evaluated once for each different text
- two of these with `OR`
- all of these on an expression instead of a column, and two columns or expressions compared with each other

The expressions (`crates/engine/src/by_column/input.rs`) are

- sums, differences and products of integers and `numeric` numbers, a `date` plus or minus an `integer`, and the difference of two dates
- `CASE` and `COALESCE` of columns and expressions
- anything else on one column alone that isn't volatile and calls no function that a user wrote, such as
  `date_trunc('month', d)` or `length(x)`: it is evaluated once for each different value, and the results of up to
  4096 values are remembered for the rest of the query
- the same on several columns together, such as `coalesce(st, 'x') || qty`: once for each different combination
- `length(x)`, which reads the array alone

Only the rows that pass are decoded. A condition that isn't in the list, or
that fails with an error for some text, is tested on the rows that the others leave. After a condition that can fail, such as
`100 / a > 1`, the arrays test no more: a later one could remove the row before the error comes.

## Sweeps

Most queries over packed arrays need nothing but numbers: conditions on packed
columns, at most one column that names the group, and sums, counts, least and
greatest numbers or statistics of packed numbers. Such a query is worked out
once, as a list of steps that knows no table, statement or session
(`crates/engine/src/query/vector/sweeping.rs`), and then runs over whole twigs
(`crates/columns/src/sweep.rs`):

- A condition gives one bit for each row of a block. Where a block's least and greatest number answer it, no row is looked at.
- Each group is a place in an array, by the distance of its number from the least one. Where there are few groups, each has four places, and neighbouring rows add to different ones. With a joined table, a list says which group a number belongs to.
- A total has 64 bits as long as that is certainly enough for the rows added so far, and then goes to one of 128.
- Several threads take twigs in turn (`query/vector/hands.rs`), and their arrays are added up at the end.

The numbers become groups only then. If `ORDER BY ... LIMIT` sorts by a total,
the first groups are picked from the numbers. Twigs that aren't packed or were
changed, and those with a sum that could overflow, are read leaf by leaf as
described below, and their groups are added to the others. The arrays of a sweep
count for the statement's [memory limit](query.md#memory).

## Groups and aggregates

`crates/engine/src/query/vector.rs` computes a query from arrays alone if

- it reads one stored table that has no policy for the user and at least about 500 rows,
- all of its conditions are in the list above,
- it groups by columns or expressions that have arrays (not `double precision`), without `ROLLUP`, `CUBE` or several grouping sets, or not at all,
- its aggregates are `count`, `sum`, `avg`, `min`, `max`, `bool_and`, `bool_or`, `stddev` and `variance` of `double precision` with their variants, without `DISTINCT` or `ORDER BY`, `count(DISTINCT x)` of anything but `double precision` and `char(n)`, and `percentile_cont` and `percentile_disc` of numbers and dates with one constant fraction, and
- their arguments are columns or expressions, and the conditions of a `FILTER` are in the list, too.

`HAVING`, window functions, sorting and the output work on the groups as usual.

If one column alone says which group a row is in, a table has the group of each of
its numbers, or of each text of the list. That is so for `GROUP BY` one column or an
expression of one, such as `date_trunc('month', d)`, and for a [join](#joins) that groups by columns of the
other table. A number that comes up for the first time goes the usual way, and all
rows with the same one take a single look into the table. Sums of columns, of products of two of
them and with `CASE` or `FILTER` then add the packed numbers
(`crates/columns/src/sums.rs`). The table has room for numbers up to 262,144 apart; with others,
with `double precision` or `numeric` keys, and with several, a hash table finds the groups.

Integers and `numeric` are added up exactly, floating-point numbers in the
order of the rows, unless [several threads](parallel.md#results) share the table. If a leaf has something that no array holds, or a product
doesn't fit into 64 bits, its rows are read one by one, and an error then is that of the
first row that causes it. After several such leaves the rest of the table is read that way.

`count(DISTINCT x)` keeps the different numbers of each group, or a number for
each different text (`crates/columns/src/groups.rs`). A set of many numbers that are close to
each other takes one bit for each.

The threads that share a table put their groups together as arrays of totals,
too. Only then do these become the groups that the rest of the query works on.
Where `ORDER BY ... LIMIT` sorts by a count or a sum first, no `HAVING` drops
any and nothing in the query could fail for one, only the groups that can be among the
first do.

A percentile collects its values and looks for the one or two that it needs,
which takes less than sorting them (`crates/engine/src/stats.rs`). If there are many, it first
counts how many lie in each of 4096 equal parts between the least and the greatest, and
then looks only through the part that has the place.

[Several threads](parallel.md) share the leaves of a large table.

## Joins

A query that groups or adds up the rows of two tables, joined by `JOIN` or
`LEFT JOIN` on one whole number of the same type in both, works on arrays too
(`crates/engine/src/query/mates.rs`). The rows of one table wait, as in every
hash join, and no two of them may have the same number. If nothing is tested on
them first, they are taken from the arrays of their columns. For each leaf of the
other table the matches are looked up, and the columns of the matching rows
become arrays next to its own. What reads only the waiting rows, such as
`GROUP BY c.name`, is evaluated once for each of them.

Joins of three or more tables, with `USING`, on other types or on several
columns pass rows on, as described for [parallel joins](parallel.md).

## Subqueries

`EXISTS` and `NOT EXISTS` that compare one whole number with one of the row around them,
and `IN` and `NOT IN` with a subquery that selects one, look the number up in a set of
those that the subquery's table has. If its conditions are in the list above, the set is made from arrays,
by [several threads](parallel.md) where they are allowed (`crates/engine/src/query/gathered.rs`).

An `EXISTS` or `NOT EXISTS` of this kind in the `WHERE` of a query on a table of
at least about 1000 rows is itself a condition on an array: the set is made before the first
row is read, and the numbers of the outer rows are looked up block by block. The other conditions are
[tested before it](query.md#execution-order) and may leave few rows, so if there are any,
the subquery's table must not have more rows than the query's.

## The first rows

`ORDER BY ... LIMIT` on one table compares the sort keys' arrays with the
last row that is among the first so far, and makes only the rows that come
before it (`crates/engine/src/query/first.rs`).

## Numbers of rows

If `row_number()`, `rank()` or `dense_rank()` is the only window call of a query
on one table, partition, sort keys and the place of each row are packed into
one integer of 64 or 128 bits, and these are sorted instead of rows
(`crates/engine/src/query/ranked.rs`). A query around it that asks for
`r = 1`, `r <= 3` or `r < 3` gets no more rows than that of each partition. One
thread does this, also where several are allowed.
