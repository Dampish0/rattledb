# JSON

`//crates/json` is a pure library. It has no SQL registration. Fallible
operations return `Result<T, types::SqlError>`. Preserve SQL NULL outside
the value as `None`. JSON null is a value whose `kind()` is `"null"`.

## Inputs and outputs

* `Json::parse(&str)` validates syntax. `as_str()` preserves all whitespace,
  numeric spelling and duplicate fields. It accepts syntactically valid
  Unicode escapes and numbers beyond the range of numeric. Extraction
  reparses the source to recover spans and decode strings.
* `Jsonb::parse(&str)` decodes surrogate pairs, rejects zero code points,
  parses numbers with `numeric::Numeric` and keeps the last duplicate.
  Fields sort by UTF-8 byte length, then bytes. `to_string()` produces
  jsonb_out, `pretty()` indents four spaces. `send()` and `recv(&[u8])`
  use a version byte of 1 and UTF-8 jsonb text without a length word.
* JSON parse errors put DETAIL and the JSON data line of CONTEXT in
  `SqlError.detail`, separated by a newline and `CONTEXT:  `. Split these
  when the wire layer supports a separate context field.
* `Input` accepts Null, Bool, Number (the type's SQL output text), Text,
  Json and Jsonb. `to_json()` and `to_jsonb()` encode one datum. Handle
  strict-function NULL propagation before conversion. Inside constructors
  `Input::Null` represents JSON null.
* Both types expose `build_array(&[Input])`, `build_object(&[Input])`
  (alternating keys and values) and `object(keys, optional_values)`
  for one or two text arrays. Pass slices of `Option<&str>`. Check SQL
  dimensions in the caller and flatten two-column arrays in row order.
* Start `ArrayAgg` or `ObjectAgg` with `default()`. Call `add(value)` or
  `add(key, value)` per row. Use `add_jsonb` on ObjectAgg for jsonb's
  NULL-key error. Use `finish()` for json or `finish_jsonb()` for jsonb.
  Empty groups yield None. Aggregates collect text until finalization.

## Rows and arrays in SQL

The engine (`crates/engine/src/rows.rs`) walks a value before it reaches
`crates/json`, so `to_json`, `to_jsonb`, `row_to_json(record [, pretty])`,
`array_to_json(anyarray [, pretty])`, the json and jsonb aggregates and
the `build` functions all agree. Arrays become arrays and records become
objects, to any depth up to 64. Numbers and booleans stay bare, except NaN
and Infinity; json and jsonb are embedded; everything else is the string
`types::format_json` writes, so dates are ISO 8601 whatever DateStyle is.
`oid` and `reg*` values are strings too, as in PostgreSQL.
An anonymous record names its fields `f1`, `f2`, ...; a subquery's row
keeps the column names. Casts from a column type to json are not consulted.

Going the other way, `json[b]_populate_record`, `_populate_recordset`,
`_to_record` and `_to_recordset` build rows in FROM, the latter two with a
column definition list (`AS x(a int, b text)`). Nested objects and arrays
fill composite and array fields. `populate_record` may also stand in a
SELECT list; the set-returning forms may not.

## Operations

* `field(&str)`, `element(i32)` and `path(&[&str])` implement -> and #>.
  A NULL path element in extraction yields SQL NULL in the caller.
  Jsonb returns borrowed subtrees with binary search for object fields.
  Json returns owned source fragments and may fail on Unicode conversion.
  Apply `text()` to a found value for ->> or #>>.
* Both types expose `kind`, `array_length`, `object_keys`, `each`,
  `each_text`, `elements` and `elements_text`. Jsonb each and elements
  borrow slices. Other row sets are vectors. Preserve their order.
* Jsonb has `contains` (@>, reverse for <@), `exists`, `exists_any`,
  `exists_all`, `concat`, `delete(&[&str])` (one or many names),
  `delete_index`, `delete_path` and `strip_nulls`
  (`Json::without_nulls` for `json`, which keeps numbers as written). Omit NULL entries
  in existence and name-deletion lists.
* `set(path, value, create)`, `insert(path, value, after)`,
  `set_lax(path, optional_value, create, optional_treatment)` and
  `delete_path` take `&[Option<&str>]`. Pass SQL defaults explicitly.
  Changes return a new value. The original remains usable on error.

## Storage and indexes

`Jsonb::encode()` writes version 1 followed by exactly one node.
`Jsonb::decode(&[u8])` validates the entire payload before exposing it.
All lengths and counts are unsigned big-endian 32-bit integers. A blob
is a byte length followed by those bytes. Node tags are one byte.

| Tag | Payload |
| --- | --- |
| 1 | null, no payload |
| 2 | UTF-8 blob without NUL |
| 3 | canonical finite Numeric::send blob, including scale |
| 4, 5 | false, true, no payload |
| 6 | count followed by that many nodes |
| 7 | pair count followed by sorted, unique key blobs and value nodes |

Freeze the version 1 numeric encoding with this format. Decoding builds
the searchable tree. The disk stream has no offset directory.

Eq, Ord, Hash and `key()` ignore numeric display scale. Keys compare as
unsigned bytes in C collation. They use the node tags with tag 0 reserved
for an empty root array, NUL-terminated strings, Numeric::key numbers,
and big-endian u64 counts before container contents. Object keys in the
stream compare by bytes in storage order. The encoding is prefix-free.
Hash uses the caller's hasher on this key. It guarantees equal hashes for
equal values without promising PostgreSQL's hash function bit pattern.

## SQL/JSON paths and limits

Compile `JsonPath::parse(&str)` once. `to_string()` normalizes the path.
Call `query`, `query_array`, `query_first`, `exists` or `matches` with
`(&Jsonb, Option<&Jsonb>, silent, zones)`. Omitted vars mean an empty object.
`zones` is the session's clock for the functions ending in `_tz` and for the
SQL/JSON functions, and None otherwise. For @? and @@ use exists and matches
with None and true. A missing
variable is an error even in silent mode. Unknown predicates produce
JSON null in query results and SQL NULL in matches.

The parser supports lax and strict accessors, ranges, last, recursive
descent, filters, variables, comparisons, arithmetic, boolean predicates,
starts with, like_regex and all item methods. like_regex takes PostgreSQL's
regular expressions with the flags i, s, m and q; x is refused (0A000), as in
PostgreSQL. The path language has no record conversion; rows convert in the
engine, as below.

`.datetime()` reads the ISO 8601 forms, or any other form with a template,
and `.date()`, `.time()`, `.time_tz()`, `.timestamp()` and `.timestamp_tz()`
convert. The result is a datetime item: comparisons follow time, and it is
written in ISO 8601 with its own zone. A conversion or comparison between
values with and without a zone needs the session's zone: it works in the
`_tz` functions and in JSON_EXISTS, JSON_VALUE, JSON_QUERY and JSON_TABLE,
and is an error (0A000) elsewhere. An index can't use a path that depends on
the zone (42P17). A precision above 6 counts as 6; PostgreSQL also gives a
warning. A precision too large for an integer is refused when the path is
read, not when it runs. `.time_tz()` of a timestamp with time zone needs a
zone like the others; PostgreSQL uses the session's even where it refuses
the rest.

Tree depth and path expression complexity are capped at 96 (54001).
Path scanning accepts at most 4096 tokens. Intermediate step results have
a cumulative 128 MiB estimated expansion budget (54000). This is not a
general memory quota. Paths materialize sequences. Short-circuiting,
partial results on errors, unusual grammar and escape errors, and
keyvalue IDs for computed values or variables may differ from PostgreSQL.
Numbers use the limits in numeric.md. Locale-dependent behavior is
unverified outside the reference server's UTF-8 C locale.

## Reference cases

src/fixtures.rs contains PostgreSQL 17.11 results for input, operators,
functions and paths. Each row gives the operation, three arguments and
the result of casting the SQL expression to text. SQL NULL uses
`<SQL NULL>`. Errors use SQLSTATE, message, detail and JSON context.
Comparison uses sign(jsonb_cmp). Row sets use string_agg with a vertical
bar separator and NULL for missing text. Path variables use {"v":4}.
The test harness also exercises round trips, ordering, containment,
malformed payloads, nesting and large input.

## SQL/JSON

PostgreSQL 17's forms work: `JSON_OBJECT`, `JSON_ARRAY` (values or a query),
`JSON`, `JSON_SCALAR`, `JSON_SERIALIZE`, `JSON_ARRAYAGG`, `JSON_OBJECTAGG`,
`x IS [NOT] JSON`, `JSON_EXISTS`, `JSON_VALUE`, `JSON_QUERY` and `JSON_TABLE`,
with the strict and unique forms of the older JSON aggregates. As in
PostgreSQL 17 there is no `KEY k VALUE v` spelling of a pair.

The parser (`sql/src/parser/json.rs`) writes each form as a call named
`#json <form> [flag | key=value]...`, so stored definitions keep them with no
new format and column renames reach the expressions inside. `json_sql.rs`
binds the call, `json_eval.rs` runs it, `json_table.rs` makes JSON_TABLE's
rows and `json_deparse.rs` prints stored expressions.

Limits: JSON_TABLE returns at most 10,000,000 rows a call (54000).
`WITH UNIQUE KEYS` follows 1000 levels of nesting (54001). Paths have the
limits above. Gaps are listed in compat.md.
