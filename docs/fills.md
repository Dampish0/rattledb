# Fills: new values for a whole column

An UPDATE of all rows of a table that gives a column a new value leaves the rows as they are.
One value for all goes into the table's definition, a value per row beside the rows.

## The same value in a new column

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
- that meets none of the obstacles in the list of [many rows](dml.md#many-rows). A column of a domain or an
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

## New values for a whole column

    UPDATE t SET price = price * 2;

An UPDATE that gives every row of a table a new value computes them from the
packed arrays of the columns that it reads, in several threads, and stores them
packed as well, in a file beside the table's (`trigger/arrays.rs`). The rows stay as they are,
and whoever reads one gets the new value ([how](#on-disk-and-in-memory)). The next such
UPDATE of the same column replaces the file. It takes a table of 5,000 rows or more, and an UPDATE

- that sets up to four columns of the types `boolean`, `smallint`, `integer`, `bigint`,
  `double precision`, `date`, `time`, `timestamp` and `timestamptz`, or `numeric`
  without a precision, whose values and WHERE [can be computed from arrays](columns.md#conditions);
- whose WHERE leaves out no row;
- that stands by itself, as above; in a transaction block it takes a `LOCK TABLE` or
  `ALTER TABLE` before it, and `max_prepared_transactions` must be 0;
- that meets none of the obstacles in the list of [many rows](dml.md#many-rows), and isn't in a
  repeatable read transaction.

A table can have such files for eight columns. Otherwise, and when a value doesn't fit,
a CHECK is against it or an expression fails, the UPDATE writes the rows as before. So it does if somebody else is writing
the table or has locked rows of it, after it has tried for 10 ms. The values
are computed before the table is locked, and once more if somebody has
changed it since. `xmin` is the UPDATE's transaction ID, and `ctid` stays.

The files go when the table gets a new one: with VACUUM FULL, CLUSTER, TRUNCATE, an ALTER TABLE that writes the rows,
or an UPDATE that changes a large share of them. Like the fills above, the first one sets a bit in the control file.

## On disk and in memory

An UPDATE that gives a column of all rows a [new value](#new-values-for-a-whole-column)
writes a fill: a heap of its own with the addresses of the rows and the new values,
packed by column (`crates/store/src/filling.rs`). Fills are numbered. The rows
stay as they are, and whoever reads one puts it together: each fill applies whose number is higher than the row's.

* A row written while its table has fills is version 5: 5, `xmin` (u32), the
  number of the last fill (u32), then the values as in version 2. Rows of the
  versions 1, 2 and 3 count as number 0.
* A row of the system heap with tag 5 and the table's file as its key leads to it: the
  fill's file, its number, the `xmin` of the rows that it gave values, and
  the column, u32 each.
* The heap's rows are parts of chunks: 1, the chunk, the part and how many parts
  it has (u32 each), then bytes. Chunk 0 has the column, how many chunks follow (u32 each), and for
  each column before it the value of a row that was stored without it, with its length (u32).
  Each other chunk begins with the addresses: how many rows and
  pages it has (u32 each), and for each page its number (u32), the first slot, how many
  rows (u16 each), and 1 if they follow each other without a gap, or else 0 and
  the slots (u16 each). The packed column follows (`crates/columns/src/stored.rs`).

The pages of a fill are logged, replayed, copied and archived like those of any heap, and
an abort or recovery takes back the file and the row that leads to it. A fill has a value for every
row that there is, so an older one for the same column goes with the commit. All of them go with the
table's file, and what writes a new one puts their values into the rows. A table has eight at most.

In memory a leaf of the [image](mvcc.md#snapshot-bridge) that a fill concerns gets a stand-in without rows
(`leaves/filled.rs`). Readers by column take the packed values from the fill. The first who needs whole
rows puts those of that leaf together, and they stay. Images of
older snapshots keep the leaves that they had.
