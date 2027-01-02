# Engine SQL Compatibility

This page describes the standalone Kaveon Engine, not SQL sent by Studio to
registered external databases. The feature list is deliberately bounded: each
row names the supported forms and notes important type, semantic, or execution
limits. “Available · bounded” means the listed form is implemented; it does
not imply that every combination works across every type, provider, or deployment. See the [Engine qualification boundaries](../engine/qualification-evidence.md) for how deployment claims are scoped.

## Current Engine support

| SQL feature | Availability | Notes |
|---|---|---|
| `SELECT` | Available · bounded | Local and object-store Parquet, Delta, and Iceberg tables resolved through the Engine catalog |
| `EXPLAIN` | Available · bounded | Plan-only logical, optimized, and distributed/physical views through the Engine statement endpoints; optimized and physical `Scan` nodes expose pinned source row/byte estimates, source provenance, and source identity when available. Row-preserving operators, joins, and set operations expose conservative bounded output caps derived from child estimates; these are upper bounds, not selectivity estimates. `TYPE IO` returns the physical-plan projection because runtime IO statistics are not available before execution. `EXPLAIN ANALYZE` executes the statement once and returns the optimized plan plus measured output-row, analysis, planning, and execution timings, followed by observed per-stage task, row, byte, and elapsed summaries. The estimate-diagnostics endpoint additionally reports exact `stage_boundaries` for measured fragment roots and final aggregate/TopN shortcut results when a physical-root estimate is available, with actual-row scope explicit (`stage_output_rows`, `query_result`, or bounded `derived_row_preserving` attribution through `Window`/`Project`/`Sort`). Unsupported output formats are rejected explicitly; plan-only forms do not start scans or worker tasks |
| `ANALYZE catalog.schema.table` | Available · bounded | Admin-only on the coordinator; stores exact metadata row counts in the coordinator's SQLite catalog, bound to the catalog and immutable storage-source identity |
| Catalog DDL: `CREATE CATALOG`, `CREATE SCHEMA`, `CREATE TABLE … WITH (location, format [, partitioned_by])`, `CALL system.register_table`, `ALTER TABLE … SET LOCATION`, `DROP CATALOG|SCHEMA|TABLE`, `SHOW CREATE TABLE`, `DESCRIBE`, `SHOW CATALOGS|SCHEMAS|TABLES` | Available · bounded | Registers existing Parquet, Delta and Iceberg tables in the durable catalog under the principal's role (admin for catalogs, analyst or admin for schemas and tables) and its [catalog access](../engine/governance.md#catalog-access) (`manage` on the catalog for schema and table changes; the metadata statements answer for granted catalogs only); columns are read from the source when omitted; a table is activated only after a metadata-only probe of its location. See the [API reference](api.md#catalog-statements) |
| Column projection and aliases | Available · bounded | Projection is strict; unknown or duplicate requested columns fail |
| `WHERE` comparisons and boolean expressions | Available · bounded | Row-level filter operator is implemented |
| `GROUP BY` | Available · bounded | Local and distributed columnar hash aggregation: partials on several threads that flush on memory pressure, a hybrid final merge that spills sub-partitions; `GROUP BY` without an aggregate is DISTINCT over the keys |
| `SUM`, `COUNT`, `COUNT_BIG`, `AVG`, `MIN`, `MAX`, `COUNT(DISTINCT ...)` | Available · bounded | `COUNT_BIG` is canonicalized to Kaveon's 64-bit `COUNT`; weighted AVG and exact DISTINCT states are mergeable across workers |
| `LIMIT`, `OFFSET`, `FETCH FIRST/NEXT … ROWS [PERCENT] [WITH TIES]` | Available · bounded | Physical limit and offset operators; `LIMIT ALL` is an explicit no-limit form; ordinary `FETCH` plans as bounded TopN, `PERCENT` lowers through a full-row-count window and ceiling threshold, and `WITH TIES` lowers through a global `RANK()` boundary and preserves offset semantics; literal percentages are validated in the inclusive 0–100 range and conflicting `LIMIT`/`FETCH` forms are rejected explicitly |
| Qualified table names | Available · bounded | `catalog.schema.table` resolution is supported by the catalog |
| `ORDER BY`, `NULLS FIRST/LAST`, TopN | Available · bounded | Local/distributed execution; Sort/TopN support bounded external merge runs |
| Equi joins | Available · bounded | INNER/LEFT/RIGHT/FULL locally and distributed (hash repartition or broadcast of the small side from exact statistics); typed INT32, INT64, UInt64, Date32, UTF-8, and LargeUtf8 keys use exact single-key hash indexes, while other supported key types use the typed composite path; comma joins with WHERE equalities become hash joins through the binder; ON conditions route like WHERE and an outer join filters its non-preserved side by single-side conjuncts |
| Residual outer joins | Available · bounded | The physical path evaluates supported residual `ON` predicates before null extension, preserving SQL TRUE/FALSE/UNKNOWN semantics. SQL binding accepts only the documented residual forms; cross-side residual predicates that cannot be safely bound are refused. Equality-key joins use distributed hash candidates, while residual-only joins use an explicit broadcast candidate path and are not claimed as repartitioned joins |
| Cross joins | Available · bounded | Local Cartesian semantics and distributed broadcast-build path |
| Semi/anti joins | Available · bounded | `IN`/`NOT IN`/`EXISTS`/`NOT EXISTS` subqueries, locally and distributed; equality-key forms hash-partition both sides and emit only the matching (semi) or non-matching (anti) left rows, with a bounded broadcast fallback when a key cannot be resolved; correlated `EXISTS`/`NOT EXISTS` on one equality are decorrelated by the binder |
| Scalar subqueries | Available · bounded | Uncorrelated scalar subqueries in WHERE/HAVING (an ungrouped aggregate, as a single-row cross join); correlated scalar aggregates, including `COUNT`, on one or two equalities; `COUNT` uses a left join and zero-fills unmatched keys; a bounded non-aggregate scalar `OFFSET n LIMIT 1` with equality-only correlations is decorrelated with per-key `ROW_NUMBER()` paging. Residual correlations, offset-only scalars, multi-row limits, and bounded derived `CROSS APPLY`/`OUTER APPLY` plus scalar correlated `VALUES` APPLY are qualified; table-valued functions and arbitrary correlated APPLY remain rejected explicitly |
| Prepared statements | Available · bounded | Principal-owned `POST /v1/prepare`, describe, execute, and close lifecycle; execution reuses typed positional/named parameter binding and the normal query path. The statement protocol also supports SQL-level `PREPARE`, `EXECUTE`, `DEALLOCATE`, `DESCRIBE INPUT`, and `DESCRIBE OUTPUT`; input metadata reports discovered positions/names, infers explicit `CAST` and double-colon type annotations, and leaves unresolved types as `unknown`, while output metadata reports projection names plus planner-inferred or explicit types |
| CTEs and derived tables | Available · bounded | Non-recursive CTEs plus a bounded single-column monotonic integer `WITH RECURSIVE` form with a finite bound, lowered to a sequence; general recursive graphs remain unsupported. Derived tables in `FROM` are supported |
| Arithmetic expressions | Available · bounded | Compatible numeric coercion for supported primitive numeric types |
| `HAVING` | Available · bounded | Post-aggregation filter |
| Aggregate `FILTER (WHERE ...)` | Available · bounded | Supported on aggregate functions, including `COUNT`, `SUM`, and `COUNT_IF`; the predicate is evaluated with SQL three-valued semantics before the aggregate state is updated |
| Window functions | Available · bounded | `ROW_NUMBER`, `RANK`, `DENSE_RANK`, `NTILE`, `PERCENT_RANK`, `CUME_DIST`, `LAG`, `LEAD`, `FIRST_VALUE`, `LAST_VALUE`, and `NTH_VALUE`, plus aggregates with `OVER (PARTITION BY … ORDER BY …)` and `ROWS`/`RANGE`/`GROUPS` frames. Value windows support documented `IGNORE NULLS` forms. Mixed-key and fully parallel window shapes remain bounded |
| `QUALIFY` | Available · bounded | Filters supported window results after window evaluation; partitioned `ROW_NUMBER` shapes are available in local and distributed plans |
| Set operations | Available · bounded | `UNION [ALL]`, `INTERSECT`, `EXCEPT`, `INTERSECT ALL`, and `EXCEPT ALL` with documented duplicate-count semantics |
| Epoch conversion | Available · bounded | On the SQL compatibility endpoint, `CURRENT_TIMEZONE()` returns the session zone. `FROM_UNIXTIME` converts seconds to a zoned timestamp rounded to milliseconds. The target defaults to the session zone or takes a literal zone or signed hour and minute pair. `FROM_UNIXTIME_NANOS` accepts integer and decimal nanoseconds within the signed 64-bit range. |
| ISO timestamps | Available · bounded | `FROM_ISO8601_TIMESTAMP` and `FROM_ISO8601_TIMESTAMP_NANOS` parse timestamps at millisecond and nanosecond precision on the SQL compatibility endpoint. `TO_ISO8601` formats dates and timestamps. A column has one zone. Literal input can specify an offset. For varying inputs, use the session zone consistently. |
| Zoned patterns | Available · bounded | `PARSE_DATETIME` accepts a literal pattern such as `yyyy-MM-dd HH:mm:ss ZZZ` for region names, or `yyyy-MM-dd HH:mm:ss ZZ` for offsets. Mixed zones in one column and arbitrary patterns are unsupported. |
| Calendar dates | Available · bounded | `DATE` reads dates and local calendar days from timestamps. `FROM_ISO8601_DATE` also accepts ordinal and ISO week dates. Named zones retain their local calendar day in `LAST_DAY_OF_MONTH`. |
| Time zones | Available · bounded | `TIMEZONE` returns a timestamp’s zone. `AT_TIMEZONE` converts an instant to a literal target zone. `WITH_TIMEZONE` attaches a zone to local time. |
| Date patterns | Available · bounded | `DATE_PARSE` accepts patterns such as `%Y-%m-%d %H:%i:%s`. `TO_DATE` and `TO_TIMESTAMP` accept numeric formats such as `yyyy-mm-dd` and `yyyy-mm-dd hh24:mi:ss`. `FORMAT_DATETIME` supports common patterns such as `yyyy-MM-dd HH:mm:ss.SSS`. Timestamp parsing here returns millisecond precision. |
| Durations | Available · bounded | `PARSE_DURATION` accepts one nonnegative quantity in ns, us, ms, s, m, h or d, rounded to milliseconds within a signed 64-bit microsecond range. `HUMAN_READABLE_SECONDS` formats absolute seconds rounded to whole seconds. |
| Date/time | Available · bounded | `EXTRACT`, `DATE_TRUNC` over DATE calendar units and second/millisecond/microsecond/nanosecond timestamps with unit and timezone preservation, `DATE_PART`/`DATEPART`, `DATE_DIFF`/`DATEDIFF`/`DATEDIFF_BIG` from nanoseconds through weeks plus calendar month/quarter/year boundaries, `DATE_ADD`/`DATEADD` (including SQL Server datepart abbreviations through microseconds and nanoseconds), bounded `DATE_BUCKET` using the SQL Server default origin, typed literal origin, or bounded row-local DATE/TIMESTAMP origin with literal or bounded row-local BIGINT widths (invalid dynamic widths return typed NULL; millisecond and microsecond buckets are qualified for timestamp inputs; nanosecond buckets remain rejected because execution timestamps are microsecond precision; unsupported origin shapes remain rejected), bounded `CONVERT`/`TRY_CONVERT` DATE styles `0`, `1`, `23`, `101`, `102`, `103`, `104`, `105`, `106`, `107`, `110`, `111`, `112`, `20`, `21`, `120`, `121`, and `126` over text columns, plus runtime timestamp style `113` (`dd mon yyyy hh:mi:ss:mmm`), bounded fixed-offset SQL Server `AT TIME ZONE` for `UTC`, `Z`, and `±HH:MM` offsets (naive DATE/timestamp values are interpreted in that offset and normalized to UTC; zoned inputs preserve their instant; NULLs remain NULL; named zones, DST rules, and dynamic/mixed zone expressions are rejected), `DATEFROMPARTS`, `DATETIMEFROMPARTS`, bounded `DATETIME2FROMPARTS` precisions `0`–`6`, bounded UTC-normalized `DATETIMEOFFSETFROMPARTS` precisions `0`–`6`, bounded `TIMEFROMPARTS` precisions `0`–`6`, `SMALLDATETIMEFROMPARTS`, `TO_CHAR`/`FORMAT` for temporal values with invariant date/time patterns, bounded invariant numeric `FORMAT` (`N0`–`N6`, `F0`–`F6`, and fixed decimal patterns), `FROM_UNIXTIME`, `TO_UNIXTIME`, `NOW`, `CURRENT_DATE`, `CURRENT_TIMESTAMP`, `DATE '…'` and `TIMESTAMP '…'` literals, typed timestamp `± INTERVAL 'n'` HOUR/MINUTE/SECOND and typed `DATE`/timestamp `± INTERVAL 'n'` DAY/WEEK/MONTH/QUARTER/YEAR; month/year shifts use calendar arithmetic and clamp month-end days. SQL Server `DATEPART(dw|weekday|w, ...)` uses the explicit default `DATEFIRST 7` numbering (Sunday=1 through Saturday=7). The common `SET DATEFIRST 7;` prefix is accepted as a no-op, and bounded `SET DATEFIRST 1` through `7` is carried immutably through local and distributed planning. General mutable session state remains outside the contract. See DATEFIRST qualification and custom DATEFIRST qualification |
| Conditional, comparison and strings | Available · bounded | `CASE`, `IF`/`IIF`, `COALESCE`/`ISNULL`, `GREATEST`, `LEAST`, `NULLIF`, `BETWEEN`, `IN`, `IS DISTINCT FROM`, `IS NOT DISTINCT FROM`, `LIKE`/`ILIKE` (Arrow kernels), `REGEXP_REPLACE`, `REGEXP_COUNT`, `REGEXP_EXTRACT`, `REGEXP_EXTRACT_ALL`, `REGEXP_SPLIT`, `CHR`, `CODEPOINT`, `STRPOS`, SQL Server `CHARINDEX`, bounded SQL Server `PATINDEX`, `CAST`, `TRY_CAST` for bounded numeric, DATE, TIME, DATETIME, SMALLDATETIME, and DATETIME2/TIMESTAMP targets with safe NULL-on-error semantics, bounded invariant SQL Server `PARSE` for strict numeric and temporal casts, bounded invariant SQL Server `TRY_PARSE` for numeric, DATE, TIME, DATETIME2, and DATETIMEOFFSET targets, `TRY(CAST(...))`, `TRY(JSON_PARSE(...))`, `CONCAT_WS`, `TRANSLATE`, concatenation, `UPPER`/`LOWER`/`LENGTH`/`LEN`/`TRIM`/`SUBSTR`/`SPLIT`/`SPLIT_PART`/`REVERSE`/`REPEAT`/SQL Server `REPLICATE`/`REPLACE`/`LPAD`/`RPAD`; SQL Server `TRIM` supports qualified BOTH, LEADING, and TRAILING character sets with NULL-preserving Unicode scalar semantics; SQL Server `LEN` counts Unicode characters and excludes trailing U+0020 spaces; `CHARINDEX` uses SQL Server's needle/value argument order, optional one-based start location, Unicode scalar positions, and returns zero when absent; bounded `PATINDEX` supports `%` and `_` wildcards, removes leading `%` before calculating the one-based Unicode position, propagates NULL, and rejects bracket classes; `LEFT`, `RIGHT`, `LPAD`, `RPAD`, `REVERSE`, `REPEAT`, `STARTS_WITH`, and `ENDS_WITH` preserve nullable `LargeUtf8` columns and count Unicode scalars; `CHR` and `CODEPOINT` operate on Unicode code points and preserve NULLs; `CODEPOINT` rejects values containing anything other than one code point; `STRPOS` and `POSITION` accept Utf8/LargeUtf8 inputs, support Unicode character positions, and `STRPOS` supports positive and negative occurrence indexes; zero occurrences fail explicitly; `CONCAT_WS` skips NULL value arguments and returns NULL for a NULL separator; `TRANSLATE` maps Unicode code points by position, keeps unmapped source characters, and removes source characters without a corresponding target; `SPLIT` returns a typed text array (preserving LargeUtf8 input width), preserves NULL inputs, supports a positive limit whose final element contains the remainder, and splits into characters for an empty delimiter; `REGEXP_COUNT` counts non-overlapping matches and preserves NULL inputs; `REGEXP_EXTRACT_ALL` returns a typed text array of non-overlapping matches, or capture group 1 when present, and preserves NULL inputs; `REGEXP_SPLIT` returns a typed text array and preserves trailing empty fields; `SPLIT_PART` preserves LargeUtf8 input width, uses one-based indexes, returns NULL out of range, and rejects non-positive indexes; `GREATEST` and `LEAST` preserve the common input type and return NULL when any argument is NULL; `REGEXP_EXTRACT(string, pattern[, group])` returns capture group 0 by default or the requested zero-based group, and returns NULL for a non-match or missing capture; SQL Server `LOG`, two-argument `LOG`, `LOG10`, and `EXP` support bounded numeric inputs with NULL propagation and non-finite results rejected |
The bounded invariant SQL Server `TRY_PARSE` and `TRY_CAST` surface also includes
`TIME`, `DATETIME`, and `SMALLDATETIME`, in addition to `DATETIMEOFFSET`. Time
and timestamp text use the Engine's microsecond-precision representation;
`SMALLDATETIME` does not emulate SQL Server minute rounding. Fixed-offset text is normalized to a UTC instant with a
`+00:00` timezone marker; invalid or NULL input returns NULL, and locale-aware
`USING` forms remain rejected. Bounded `TRY_CAST(... AS DECIMAL(p,s))` returns
typed NULL on malformed or overflowing input. Strict invariant `PARSE` targets
use the same typed cast boundary; culture-aware `USING` forms remain rejected.

SQL Server `DATENAME` millisecond, microsecond, and nanosecond parts are
available for typed timestamp expressions. The nanosecond spelling follows the
Engine's microsecond execution precision and is not a claim of 100-nanosecond
`datetime2` storage.

| `ROW(...)`, `MAP(...)`, and `MAP_FROM_ENTRIES(...)` constructors | Available · bounded | Produces typed Arrow `StructArray`/`MapArray` values from list inputs with null-preserving child values; `MAP_FROM_ENTRIES` accepts `ARRAY[ROW(key, value)]`, preserves NULL outer rows, and rejects NULL or duplicate keys; `SPLIT_TO_MAP` parses delimited text into typed text maps, rejects empty delimiters and duplicate keys, and preserves NULL rows; `SPLIT_TO_MULTIMAP` groups repeated keys into ordered text arrays; 32-bit and 64-bit-offset list arrays, including mixed-offset comparisons, share the same semantics; `ROW(...).field`, row equality and lexicographic ordering, null-preserving element-wise array equality/inequality and lexicographic ordering, order-independent map equality, map subscript lookup, `MAP_KEYS`, `MAP_VALUES`, and SQL-compatible `MAP_CONTAINS_KEY(map, key)` (plus the legacy `CONTAINS_KEY` alias) expose typed projections; ordered map comparison remains open |
| Array and map functions/subscripts | Available · bounded | Numeric, text, and boolean `ARRAY[...]` literals preserve typed elements, including signed and unsigned 8/16/32/64-bit integers, `Float32`, and microsecond/nanosecond `TIME`; `SEQUENCE` builds bounded BIGINT ranges with inferred or explicit direction; `ZIP` builds typed row arrays and pads shorter inputs with NULL; `ARRAY_FIRST` and `ARRAY_LAST` return typed elements or NULL for empty/NULL arrays; `FLATTEN` concatenates nested typed arrays and preserves outer NULLs; `TRIM_ARRAY` removes a validated non-negative suffix count; `ARRAY_REPEAT` repeats typed numeric, text, boolean, date, and time scalars with a bounded non-negative count and preserves NULL elements; `ARRAY_UNION`, `ARRAY_INTERSECT`, and `ARRAY_EXCEPT` deduplicate typed values with SQL NULL equality and preserve list offsets; `ARRAY_CONCAT` accepts two or more matching typed lists; `CARDINALITY` over arrays and maps, `CONTAINS`, `ARRAYS_OVERLAP`, `ARRAY_POSITION`, `ARRAY_JOIN`, `ARRAY_APPEND`, `ARRAY_PREPEND`, `ARRAY_REMOVE`, `ARRAY_DISTINCT`, `ARRAY_SORT`, `ARRAY_REVERSE`, positive and negative-stride array slices, and one-based/negative `ELEMENT_AT` over numeric, text, and boolean lists/maps; `ARRAY_HISTOGRAM` preserves integer, floating-point, decimal, date, timezone-less timestamp, boolean, and UTF-8 key types with deterministic ordering and null-element omission; 64-bit-offset lists are normalized for the supported scalar functions when their offsets fit the 32-bit execution representation; date, decimal, and second/millisecond/microsecond/nanosecond timestamp arrays preserve their element types with qualified `CARDINALITY`/`ARRAY_POSITION` coverage; broader element types and function combinations remain open |
| `SUBSTR`, `SUBSTRING` | Available | Positions count Unicode code points for text and bytes for binary data. Positive positions start at one. Negative positions count from the end. Zero, out-of-range starts and nonpositive lengths return an empty value. A null argument returns null. |
| `X'FF 00 11'` | Available | Hexadecimal binary literal. For example, `SUBSTR(X'FF 00 11', -2)` returns the bytes `00 11`. |
| `ABS`, `CEIL`, `CEILING`, `FLOOR`, `ROUND`, `SIGN`, `TRUNCATE`, `MOD` | Available · bounded | DECIMAL and NUMBER inputs use decimal arithmetic. `ROUND` rounds ties away from zero and accepts negative places. `TRUNCATE` drops digits toward zero. Its two-argument form supports DECIMAL. |
| `FORMAT_NUMBER(value)` | Available · bounded | Returns display text for BIGINT and DOUBLE. For example, `FORMAT_NUMBER(1234567)` returns `1.23M`. The function drops fractional input before selecting a suffix. Use the original numeric value for sorting and aggregation. |
| `FROM_BASE(text, radix)` and `TO_BASE(value, radix)` | Available · bounded | Convert signed BIGINT values using bases 2 through 36. For example, `FROM_BASE('-ff', 16)` returns −255. An invalid digit, an invalid radix or a value outside the signed range raises an argument error. |
| `PARSE_DATA_SIZE` and `PARSE_PRESTO_DATA_SIZE` | Available · bounded | Return whole bytes as DECIMAL(38,0). Use a nonnegative number immediately followed by B, kB, MB, GB, TB, PB, EB, ZB or YB. Each step multiplies by 1024. Fractional bytes are discarded after conversion. For example, `PARSE_DATA_SIZE('1.5kB')` returns 1536. |
| Fixed-width text | Available · bounded | For direct `CAST(... AS CHAR(n))` inputs, length and reversal include padding. Trim functions remove that padding before applying a custom character set. For example, `RTRIM(CAST('aba' AS CHAR(6)), 'a')` returns `ab`. |
| Binary `LENGTH`, `REVERSE`, `CONCAT` and `\|\|` | Available | Length counts bytes. Reversal and concatenation preserve arbitrary byte values. For example, `REVERSE(X'00FF')` returns `X'FF00'`. |
| Binary `LPAD` and `RPAD` | Available · bounded | The target length is in bytes. Both functions keep the leftmost bytes when shortening. Padding repeats a nonempty byte sequence and takes a partial final repetition as needed. Output is limited to 64 MiB per batch. |
| `TO_BASE32` and `FROM_BASE32` | Available · bounded | Encode bytes with the uppercase RFC 4648 alphabet. Decode text or binary input with optional trailing padding. The batch size check uses a 64 MiB upper bound on output. |
| `CRC32` and `XXHASH64` | Available | CRC32 returns an unsigned 32-bit checksum as BIGINT. XXHASH64 returns eight bytes in big-endian order using seed zero. |
| `CAST(value AS VARBINARY)`, `TRY_CAST(value AS VARBINARY)` | Available · bounded | Text becomes UTF-8 bytes. Binary input retains its bytes. An untyped null becomes a binary null. |
| `TO_HEX`, `FROM_HEX`, `TO_BASE64`, `FROM_BASE64`, `TO_BASE64URL`, `FROM_BASE64URL` | Available | Encoders accept binary input. Decoders accept text or bytes. URL-safe Base64 uses `-` and `_` in place of `+` and `/`. For example, `TO_BASE64URL(X'FBFF')` returns `-_8=`. |
| `TO_UTF8`, `FROM_UTF8` | Available · bounded | `FROM_UTF8(bytes)` replaces malformed sequences with U+FFFD. Supply an empty string to drop them, a single character to replace them, or a Unicode scalar value as an integer. Invalid scalar values raise an argument error. |
| `FROM_BIG_ENDIAN_32`, `FROM_BIG_ENDIAN_64`, `FROM_IEEE754_32`, `FROM_IEEE754_64` | Available | Decode exactly four or eight bytes in network byte order. Integer results are signed. Floating-point results are REAL or DOUBLE. For example, `FROM_BIG_ENDIAN_32(X'FFFFFFFE')` returns −2. |
| Literals against columns | Available · bounded | Integer literals push down to narrow integer and Date32 columns; integer and decimal literals meet double columns; text literals against Date32 columns are coerced on every reader |
| `SUM(DISTINCT)`, `AVG(DISTINCT)` | Available · bounded | Exact mergeable distinct state |
| `APPROX_COUNT_DISTINCT`, `APPROX_DISTINCT`, `APPROX_PERCENTILE` | Available · bounded | Unweighted estimates include error information on the query record. Only compatible sketches can answer from current statistics. See [Approximate aggregates](#approximate-aggregates) |

General lake-table index and constraint DDL is intentionally fail-closed:
`CREATE INDEX`, `CREATE UNIQUE INDEX`, `DROP INDEX`, and
`ALTER TABLE ... ADD CONSTRAINT` are not accepted. `clustered_by` and Bloom
filters are physical layout hints, not transactional indexes or uniqueness
constraints. The supported integrity surface is the qualified KaveonDB
typed-row contract; broader constraint/index DDL requires durable catalog
metadata, writer enforcement, snapshot-replacement semantics, and restart /
distributed qualification before it can be advertised.

`REGEXP_LIKE(value, pattern)` supports literal-pattern text-column predicates
with SQL NULL propagation.

Result values preserve logical text at the client boundary: Arrow `Utf8View`
values serialize as ordinary strings in direct rows and nested values, and
`Utf8View` map keys retain their string keys. This result-serialization behavior is part of the Engine client contract.

The bounded `DATE_BUCKET` surface also accepts `week` as a seven-day unit and
normalizes wider calendar widths before arithmetic (for example, two weeks is
fourteen days and two years is twenty-four months). Typed custom origins are
advanced by the complete bucket offset. Calendar buckets normalize typed
TIMESTAMP origins to the DATE arithmetic domain; time-of-day buckets retain
timestamp precision. Focused regression cases live in the tracked SQL planner
and server differential tests; the published release boundary is in the
[qualification summary](../engine/qualification-evidence.md).

`JSON_ARRAY_CONTAINS(json_array, value)` supports boolean, integer,
floating-point, and text needles. It preserves NULL inputs, returns NULL for
malformed JSON, and returns `false` for valid non-array JSON values.

The SQL Server/Fabric trigonometric scalar spellings `SIN`, `COS`, `TAN`,
`ASIN`, `ACOS`, `ATAN`, `DEGREES`, `RADIANS`, and `PI` are qualified for the
bounded finite numeric contract with NULL propagation.

SQL Server's `ATN2(y, x)` spelling uses the same typed two-argument arctangent
path; `ATAN2` remains the generic SQL-compatible name.

`DATEPART(week|wk|ww, value)` uses SQL Server's default `DATEFIRST 7`
Sunday-first week-one numbering unless a bounded `SET DATEFIRST 1..7`
prefix is supplied. The selected value is encoded in the immutable plan so
local and distributed workers share the same weekday/week semantics; invalid
values remain explicitly rejected.

`DATEPART(tzoffset, value)` supports timestamp values carrying a
fixed `UTC`, `Z`, or `±HH:MM` offset and returns signed minutes. Naive values,
named zones, and malformed or out-of-range offsets fail closed.

`JSON_ARRAY(...)` constructs a JSON array from scalar arguments and preserves
SQL NULL arguments as JSON `null`; its bounded `ABSENT ON NULL` form omits
NULL elements. `JSON_OBJECT(key : value, ...)` (or the
equivalent `key VALUE value` form) constructs an object from scalar pairs; the
bounded surface also accepts comma-separated key/value pairs, preserves SQL
NULL values as JSON `null`, supports `ABSENT ON NULL`, and rejects null or
duplicate keys. `JSON_PARSE` validates a text document,
`JSON_FORMAT` emits canonical JSON,
and `JSON_QUERY`/`JSON_EXTRACT` preserve object and array results. Their paths
support dotted keys, quoted bracket keys, numeric array indexes, and array
wildcards (`[*]`); a wildcard result is collected as a JSON array. `JSON_VALUE`
and `JSON_EXTRACT_SCALAR` return only scalar values and therefore return NULL
for object, array, or wildcard-array results. `JSON_EXISTS` reports whether a
supported path resolves, including a path that resolves to JSON null. Full
SQL/JSON coercion, error/empty clauses, recursive descent, and the broader
external path grammar remain outside the qualified surface.
SQL Server `ISJSON(text[, type_constraint])` is qualified for the `VALUE`,
`ARRAY`, `OBJECT`, and `SCALAR` constraints: it returns integer `1` when the
document matches, `0` for invalid/non-matching input, and NULL for NULL text.
Other constraint values remain explicitly rejected.

## Geometry normalization

`ST_PointOnSurface(geometry)` returns a planar point with the original SRID, or NULL for empty or NULL input. For valid polygons it takes the midpoint of the widest interior span on a horizontal cut near the middle, accounting for holes. A tie selects the leftmost span. The polygon result is two-dimensional. For multipoints and linestrings it picks an existing vertex nearest the centroid, preferring interior vertices for lines and preserving the selected vertex’s elevation. A point returns itself.

`ST_Normalize(geometry)` returns a geometry in canonical coordinate order. It accepts points, multipoints, linestrings and polygons. It preserves duplicate points and the spatial reference. Multipoints sort by X then Y. Lines use the lexicographically smaller direction. Polygon rings start at their smallest coordinate, with clockwise shells, counterclockwise holes and sorted holes. Use valid rings. Normalization does not repair invalid geometry or reproject coordinates.

## Bing map tiles

The Engine implements the following Bing tile functions with Trino 483 result
types and values: `bing_tile(x, y, zoom)`, `bing_tile(quadkey)`,
`bing_tile_at(latitude, longitude, zoom)`, `bing_tile_coordinates(tile)`,
`bing_tile_polygon(tile)`, `bing_tile_quadkey(tile)`,
`bing_tile_zoom_level(tile)`, `bing_tiles_around(latitude, longitude, zoom)`,
and `bing_tiles_around(latitude, longitude, zoom, radius_km)`. `BingTile` is a
distinct SQL result type; its Trino JSON value is an object with `x`, `y`, and
`zoom` integer fields. Coordinates return `row(x integer, y integer)`, polygons
return `Geometry`, quadkeys return `varchar`, zoom levels return `tinyint`,
and both neighborhood overloads return `array(BingTile)`. Constructor,
coordinate, quadkey, polygon, zoom, and neighborhood behavior is covered by
focused Trino 483 vectors and local-versus-two-worker execution tests.

`geometry_to_bing_tiles(geometry, zoom)` returns `array(BingTile)` and is
implemented for the geometry shapes represented by the Engine's native spatial
type: points, multipoints, linestrings and polygons. It returns NULL for NULL
input and an empty array for empty geometry. Inputs outside the Web Mercator
latitude and longitude bounds, invalid zoom levels, and covering sets beyond
the Trino work limits fail with an argument error. Focused vectors cover points,
multipoints, lines, polygons with holes, tile-boundary points, empty and NULL inputs; a
two-worker HTTP execution test checks the result type and serialized tile
values. This does not qualify geometry types that the native shape model cannot
represent, including multilinestrings, multipolygons and geometry collections.

## Compare grouped results

`checksum(value)` returns eight bytes (VARBINARY). Row order does not affect the result. Duplicates count, each NULL contributes a fixed value, and an empty input returns NULL. Workers sum signed contributions using decimal partial states. The final step emits the low 64 bits in little-endian order.

```sql
SELECT to_hex(checksum(x)) AS digest
FROM (VALUES (1), (2), (NULL)) AS t(x)
```

The example returns `EA51BC7B38D908D5`. Grouping and `FILTER` are supported. Use the same types on both sides, including decimal precision and scale. Tested inputs include signed integers, floating-point values, decimals, booleans, text, binary, dates, timestamps without time zone, arrays, maps and rows. Direct fixed-width CHAR casts exclude trailing spaces. Values already materialized as VARCHAR retain their spaces. Window and DISTINCT forms are unsupported.

Use this aggregate to flag differences quickly. Equal checksums can collide. For exact validation compare the schema, values, NULLs and duplicate counts directly.

## Approximate aggregates

### Numeric histograms

`numeric_histogram(buckets, value [, weight])` returns a map from approximate centers to accumulated weights. The default weight is one. NULL observations and NULL weights are skipped. Use a constant integer limit of at least two. The limit bounds the output, while partial states retain all input pairs until the final merge. Results can depend on observation order for large groups. The aggregate supports `FILTER` but rejects `DISTINCT` and window calls.

### Sketch aggregates

The two sketch aggregates below report estimates in the query record through
`execution.approximate`, a list of `{function, argument, sketch, error, error_kind}`.
Exact `COUNT(DISTINCT)` remains exact by default.

| Function | Result | Sketch | Error stated |
|---|---|---|---|
| `APPROX_COUNT_DISTINCT(col)` | `BIGINT` estimate of distinct non-null values | HyperLogLog with 4,096 registers and canonical text hashes. Can use current table statistics. | Relative standard error of about 1.6% |
| `APPROX_DISTINCT(col [, e])` | `BIGINT` estimate of distinct non-null values | HyperLogLog with typed hashes. Scans input rows even when statistics are current. | Target relative standard error `e` defaults to 0.023. Precision ranges from 4 to 16 bits. |
| `APPROX_PERCENTILE(col, p)` | `BIGINT` for integers, `REAL` for single-precision floats and decimals, `DOUBLE` for double-precision floats | KLL, k = 200 | Approximate rank error of 1.65% at about 99% confidence |
| `APPROX_PERCENTILE(col, ARRAY[p, …])` | An array of the scalar result type. Preserves the order of fractions and repeated fractions. | KLL, k = 200 | Same rank error per fraction |
| `APPROX_PERCENTILE(col, weight, p)` | Same scalar or array type as the unweighted form. Finite weights must be at least one. | Bounded weighted centroids with interpolation | No guaranteed rank bound |
| `APPROX_PERCENTILE(col, weight, p, accuracy)` | Scalar or array. Use positive weights and a constant accuracy strictly between zero and one. A positive infinite weight selects the maximum. | Discrete weighted ranks. Smaller accuracy increases the buffer up to 65,536 observations. | No guaranteed rank bound |
| `APPROX_COUNT_DISTINCT_STATE(col)` | `VARCHAR`: the HyperLogLog sketch itself — its compact bytes, base64, the encoding the statistics document stores — so a client merges it with others (register-wise maximum; merges are exact, whatever the partitioning) | HyperLogLog, p = 12 | None: the state is exact; its estimate carries the error above |
| `COLUMN_STATISTICS(col)` | `VARCHAR`: the column's read profile over the rows aggregated as JSON — `nulls`, `min`, `max` (exact), `distinct` (HyperLogLog, base64), `quantiles` (KLL, base64; null for booleans and text) — what `ANALYZE … WITH (sketches = true)` records per column, over any group | HyperLogLog p = 12, KLL k = 200 | None: the profile is the state |

- `col` is a column reference (`*` is refused). `APPROX_COUNT_DISTINCT`,
  `APPROX_COUNT_DISTINCT_STATE` and `COLUMN_STATISTICS` take any sketchable
  type — booleans, integers, floats, decimals, text, dates, timestamps,
  and dictionaries over them; `APPROX_PERCENTILE` takes integers, floats
  and decimals (dates and timestamps are refused). The two state-returning
  functions are what `ANALYZE` runs on the workers; their results are not
  estimates, so the record's `execution.approximate` does not list them. The
  fractions are numeric constants in `[0, 1]`; `DISTINCT` inside an
  `APPROX_*` call is refused. Over no non-null values the count is `0` and
  a percentile is null.
- **Percentile ranks.** For six values from 1 through 6, the median below is
  4. At a boundary between two ranks, the query selects the upper value.
  The array result is `[6, 2, 4, 4]`. Larger inputs can require sketch
  compaction, so an estimated rank can differ from the exact rank.

  ```sql
  SELECT APPROX_PERCENTILE(x, 0.5) AS median,
         APPROX_PERCENTILE(x, ARRAY[0.9, 0.2, 0.5, 0.5]) AS percentiles
  FROM (VALUES (1), (2), (3), (4), (5), (6)) AS samples(x);
  ```

- **Choosing precision.** Use a numeric constant between 0.0040625 and 0.26
  for `e`. Smaller errors require more memory per group. For example,
  `SELECT APPROX_DISTINCT(user_id, 0.01) FROM events` requests a 1% standard
  error. A single estimate can differ from the true count by more than 1%.
  The two distinct-count functions can return different estimates for the
  same input. Use `COUNT(DISTINCT user_id)` when the result must be exact.
- **From statistics.** For `APPROX_COUNT_DISTINCT(col)` and `APPROX_PERCENTILE`,
  an ungrouped statement over one table with no
  predicate whose statistics are current for the statement's pinned
  source version and carry the column's sketch (`ANALYZE … WITH (sketches
  = true)`) answers with no scan: `execution.mode = "context"`,
  `execution.detail = "statistics at <version> (hyperloglog p=12, kll
  k=200)"`. When `ANALYZE … WITH (distinct = true | columns = …)` counted
  the column exactly, the exact count answers and the note reads `sketch:
  "exact count", error: 0`. Statistics for another version, a predicate, a
  grouping, a join, or a missing sketch take the computed path; the
  statistics object holds one sketch per column for the whole table, so a
  grouped or filtered statement is never answered from it.
- **Computed.** Otherwise the aggregate builds its sketch over the scanned
  rows — a partial sketch per worker thread, merged on the final stage
  through the same encoded partial state every aggregate uses, memory
  accounted like any other state — and returns the estimate. HyperLogLog
  registers merge exactly, so a distinct count is the same on every
  execution path; a KLL sketch merged from partials compacts differently
  from one built in sequence, so a percentile agrees across paths within
  its rank error (the differential sweep compares approximate results
  within a tolerance rather than as text).
- **`approximate = true`** (`settings.approximate` or `SET SESSION
  approximate = true`) lets the planner answer a plain `COUNT(DISTINCT
  col)` from a HyperLogLog sketch exactly as `APPROX_COUNT_DISTINCT`
  would, under COUNT's output name; the record's note names the function
  as written (`COUNT`). Off by default.
- **`use_statistics = false`** stands every answer from statistics aside:
  `APPROX_*` computes over the rows and `COUNT(*)`/`MIN`/`MAX` scan;
  `execution.detail` ends with `statistics bypassed` when the statistics
  would have answered. File skipping by the statistics' bounds still
  applies.

### Transactional source `INSERT … SELECT`

KaveonDB supports a bounded product-record source copy: one same-kind
`kaveon.product` table, direct `id` and `document_json` projection, pinned
snapshot, owner isolation, and a 1,000-row cap. A literal `id IN (...)`
predicate may narrow the source. It reuses product conflict and revision-CAS
semantics. Joins, other filters, CTEs, arbitrary expressions,
cross-kind copies, lake/external sources, and arbitrary unbounded source scans
remain rejected. `RETURNING id, revision, document_json` is qualified from the
staged snapshot with or without the literal `id IN (...)` filter; the unfiltered
form still expands at most 1,000 source records. This is not general lake-table
DML.

## Bounded compatibility aliases

### Statement time

`CURRENT_DATE` returns the UTC calendar date. `CURRENT_TIMESTAMP` and `now()` return the same zoned UTC timestamp at millisecond precision. The coordinator captures one instant for the statement. `GETDATE()`, `GETUTCDATE()`, `SYSDATETIME()` and `SYSUTCDATETIME()` return the same clock reading as unzoned UTC with microsecond precision.

### Bit operations

`GET_BIT(value, offset)` returns a Boolean. `SET_BIT(value, offset [, bit])` preserves the input width and defaults to setting the bit. Offsets start at zero in the least significant bit of the rightmost byte. Negative and out-of-range offsets fail. Supply zero or one for the optional bit.

`LEFT_SHIFT` and `RIGHT_SHIFT` use logical zero fill. Negative amounts reverse the shift direction. `BIT_COUNT(value)` returns a bigint for the stored width, so `BIT_COUNT(CAST(-1 AS INTEGER))` returns 32. These forms support signed integer and binary inputs. Kaveon uses signed tiny integers and Boolean bit results. Use explicit casts where type widths matter.

### SQL Server/Fabric compatibility aliases

The Engine accepts a deliberately bounded set of SQL Server/Fabric spellings:
`[bracketed_identifiers]`, `TOP n`, bounded `TOP n PERCENT`, `TOP n PERCENT WITH TIES`, and `TOP n WITH TIES`
with `ORDER BY`, `ISNULL`, `DATEADD`, `DATEDIFF`, `DATEPART`, `GETDATE`,
`GETUTCDATE`, `SYSDATETIME`, `SYSUTCDATETIME`, `ISDATE`, `ISNUMERIC`, `TRANSLATE`, `LEFT`, `RIGHT`, `REVERSE`, `STUFF`, `SPACE`, `TRIM` (including qualified BOTH, LEADING, and TRAILING character sets), `LTRIM`, `RTRIM`, unstyled `CONVERT`, and
unstyled `TRY_CONVERT` (including qualified numeric and UTF-8 text targets).
Literal DATE conversion styles `0`, `1`, `23`, `101`,
`102`, `103`, `104`, `105`, `106`, `107`, `110`, `111`, `112`, `20`, `21`,
`120`, `121`, and `126` are normalized to ISO dates;
runtime column style evaluation remains bounded. Runtime timestamp conversion
also accepts the implemented date-only styles `0`, `1`, `23`, `102`, `103`,
`104`, `105`, `106`, `107`, `110`, `111`, and `112`, returning midnight for
valid values and NULL under `TRY_CONVERT` for malformed values. Datepart
abbreviations such
as `dd`, `mm`, `yyyy`, `wk`, `mi`, and `ss` are normalized to the canonical
vectorized date operators. `DATEADD` also accepts `weekday`/`dw`/`w` and
`dayofyear`/`dy`/`y` as day-equivalent offsets, while `DATEPART` accepts those
aliases under Kaveon's deterministic calendar convention. `DATEPART` and
`DATENAME` also accept `iso_week`/`isowk`/`isoww` with ISO-8601 numbering;
the existing non-ISO `WEEK` contract remains separate. This is a
read-compatibility layer, not a claim of general T-SQL parity. The common
default read-session prefixes `SET ANSI_NULLS ON`, `SET QUOTED_IDENTIFIER ON`,
`SET ANSI_WARNINGS ON`, `SET NOCOUNT ON`, and `SET DATEFIRST 1..7;` are
accepted as read prefixes. The selected DATEFIRST value is encoded in the
plan so every worker uses the same immutable weekday/week semantics; invalid
values remain unsupported. `ISNULL`, `DATEADD` (including microsecond offsets on
microsecond-or-finer timestamps and nanosecond offsets on nanosecond
timestamps), `DATEDIFF`, `DATEDIFF_BIG`, and `DATEPART` are
qualified across the local and three-worker Parquet differential paths.
`TOP PERCENT`, `TOP PERCENT WITH TIES`, and `TOP WITH TIES` are distributed-qualified when their
`ORDER BY` keys define a deterministic order. Without a complete tie-breaker,
SQL permits different tied rows and the qualification is withheld. Unsupported
`CONVERT` style codes, procedural T-SQL,
and unsupported SQL Server functions remain rejected explicitly.

The bounded identifier/string aliases also include `QUOTENAME` (square-bracket
or double-quote delimiters, with the 128-character limit) and
`STRING_ESCAPE(value, 'json')`; unsupported delimiter and escape-mode forms
fail closed.
SQL Server `SOUNDEX` and `DIFFERENCE` are also qualified for bounded ASCII
alphabetic text. `SOUNDEX` returns the invariant four-character code and
`DIFFERENCE` returns the number of matching code positions, with NULL
propagation. Non-ASCII input returns NULL rather than being transliterated or
silently interpreted under a worker-local code page; arbitrary locale-aware
phonetic behavior is outside this contract.
`FORMATMESSAGE` is qualified for literal templates with positional `%s`, `%d`,
`%i`, `%u`, and escaped `%%` tokens, with NULL propagation. `%i`/`%d` use
signed decimal text and `%u` accepts unsigned integer inputs. Width, precision,
numbered arguments, locale-aware forms, and message-ID lookup remain explicit
rejections.

`ISNULL` requires exactly two arguments and preserves the first argument's
type; `LEN`, UTF-8 byte-count `DATALENGTH`, `IIF`, `CHARINDEX`, `STUFF`, and `SPACE` are also qualified on the
distributed path. `STUFF` uses one-based Unicode scalar positions and returns
NULL for invalid start/length values; `SPACE` accepts bounded row-local counts,
preserving NULL and returning NULL for negative counts.
`ISJSON(text[, VALUE|ARRAY|OBJECT|SCALAR])` is qualified on the same bounded
distributed path, with SQL Server's integer validity result and NULL input
semantics; other type constraints fail closed.
SQL Server `ASCII`, `UNICODE`, bounded `CHAR`, and bounded `NCHAR` are qualified as an
invariant UTF-8/byte contract: `ASCII` returns the leading ASCII scalar and
NULL for a non-ASCII leading scalar, `UNICODE` returns the leading Unicode
scalar, and `CHAR` accepts integer values 0 through 255, returning NULL outside
that range. `NCHAR` accepts valid Unicode scalar values and returns NULL for
NULL, surrogate, negative, or out-of-range values. Locale/code-page conversion
is not claimed. `NULLIF` is qualified for row-local scalar expressions and
preserves SQL NULL-on-equality semantics through the vectorized conditional
path.
SQL Server `ROUND` is qualified for one- and two-argument forms plus the
bounded third `operation` argument (`0` round, `1` truncate toward zero), with
NULL propagation and explicit rejection of other operation values.
The bounded SQL Server table-valued `STRING_SPLIT` form is also qualified for
scalar value/separator inputs (including row-local expressions through
`CROSS JOIN LATERAL` or bounded `CROSS APPLY`) and literal ordinal mode `0`/`1`, lowering to `SPLIT`
plus `UNNEST`; arbitrary table-valued functions and dynamic ordinal modes
remain rejected.
`EOMONTH` is translated to the typed calendar operators and returns a `DATE`
for date or timestamp inputs, including a row-local month offset. Its
qualification is limited to those input types; it does not imply support for
the broader SQL Server date-construction family. `DATEFROMPARTS` is qualified
for valid year/month/day parts, `DATETIMEFROMPARTS` is qualified for valid
calendar and time parts, `DATETIME2FROMPARTS` is qualified for valid calendar
and time parts at precisions 0 through 6, bounded UTC-normalized
`DATETIMEOFFSETFROMPARTS` is qualified at precisions 0 through 6,
`TIMEFROMPARTS` is qualified for valid time parts at precisions 0 through 6,
and `SMALLDATETIMEFROMPARTS` is
qualified for valid calendar parts with minute precision, with SQL Server-style
NULL propagation and explicit
rejection of invalid calendar dates or unsupported arities.
`DATETRUNC(datepart, value)` is a qualified SQL Server alias for the same
typed `DATE_TRUNC` path, with the identical supported datepart and precision
boundary.
SQL `CAST`/`TRY_CAST` and SQL Server `CONVERT`/`TRY_CONVERT` to `TIME` are
qualified for UTF-8 text and existing Arrow time values at microsecond
precision. Strict casts reject malformed values; safe forms return typed NULL
for malformed or NULL input. Other
numeric and timestamp-to-time coercions remain outside this bounded contract.
The SQL Server time-text styles `8`/`108` (`HH:MM:SS`) and `114`
(`HH:MM:SS:mmm`) are also qualified for strict and safe conversion, with
malformed values rejected or nulled respectively; other time styles remain
unsupported. See
`TIME conversion styles`.
`DATEADD` over microsecond `TIME` values is qualified for fixed-duration
hour, minute, second, millisecond, and microsecond units with modulo-day
wrapping; calendar and nanosecond units remain unsupported. See
`TIME DATEADD`.
`DATENAME` is qualified for calendar parts and returns deterministic English
month/weekday names or textual numeric parts; its bounded `tzoffset` form is
qualified for timestamps carrying a fixed timezone offset and returns the
SQL Server-shaped signed `+HH:MM`/`-HH:MM` text. NULL timestamps propagate
to NULL, while naive timestamps and named zones are rejected explicitly;
locale/session-language formatting is intentionally not claimed. See
`DATENAME(tzoffset)` qualification.
`ISDATE` returns a non-null boolean validity result for text and temporal
inputs; numeric values are not interpreted as epoch dates.
`ISNUMERIC` returns a non-null boolean result for native numeric values and
text accepted by the safe numeric cast; locale-specific currency parsing is
not claimed.
Runtime `TRY_CONVERT(DATE, text, style)` for styles `0`, `1`, `23`, `101`, `102`, `103`, `104`, `105`, `106`, `107`, `110`, `111`, `112`, `20`, `21`, `120`, `121`, and `126`
returns NULL for malformed and NULL inputs.
`CONVERT(VARCHAR, expression)` and `TRY_CONVERT(VARCHAR, expression)` are
also qualified, as is `TRY_CAST(expression AS VARCHAR)`; unbounded
`NVARCHAR` uses the same Engine UTF-8 text representation at the planner
boundary. Sized
`VARCHAR(n)`, `NVARCHAR(n)`, `CHAR(n)`, and equivalent text casts are qualified
for a bounded UTF-8 contract: the width counts Unicode scalars, variable-width
forms truncate without padding, and `CHAR(n)` truncates then pads with U+0020.
The contract is deliberately not a SQL Server code-page or UTF-16 storage
emulation; binary-style, locale-sensitive, and unbounded expansion semantics
remain outside the boundary. Lengths above 1,000,000 scalars and sized text
`CONVERT` style codes fail closed.
Unstyled `TRY_CONVERT(DATETIMEOFFSET, expression)` is qualified for invariant
fixed-offset text inputs, with malformed and NULL values returning NULL through
the safe-cast path. Strict `CONVERT(DATETIMEOFFSET, expression)` uses the same
parser and fails the statement for malformed non-NULL input. Styled literal `CONVERT`/`TRY_CONVERT` to the T-SQL timestamp family is also
planner-qualified: ISO date-time styles preserve the supplied time, while
date-only styles produce midnight. Runtime text-column timestamp styles now
have local vectorized evaluator coverage for ISO styles `20`, `21`, `120`,
`121`, and `126`, date-only styles through `112`, and SQL Server style `113`
(`dd mon yyyy hh:mi:ss:mmm`) with invariant English month names, with
`TRY_CONVERT` NULL/error behavior. Styles `20`, `21`, `120`, `121`, `126`,
`101`, and `113` are covered by the documented timestamp conversion boundary.
`LEFT` and `RIGHT` support bounded Unicode scalar text lengths and preserve
NULLs. `REVERSE` uses the same Unicode scalar and NULL-preserving behavior.
Arrow `Utf8View` inputs are accepted and return ordinary `VARCHAR` output.
`TRIM`, `LTRIM`, and `RTRIM` are qualified for ASCII-space boundary trimming
with NULL preservation.
`TRANSLATE` supports Unicode scalar position mapping, SQL Server's
first-match behavior, unmapped-character preservation, source-only removal,
and NULL propagation.
`STRING_ESCAPE(value, 'json')` is qualified for UTF-8 text with SQL Server
NULL propagation; escape modes other than `json` are rejected explicitly.
`QUOTENAME` supports default square-bracket and double-quote delimiters,
doubles closing delimiters, preserves NULLs, and returns NULL for identifiers
longer than 128 Unicode characters; other delimiters are rejected explicitly.
SQL Server `REPLICATE(text, count)` is accepted through the bounded Unicode
`REPEAT` path for non-negative integer-literal or bounded row-local `BIGINT`
expressions (including arithmetic and casts); NULLs propagate and a negative
count returns NULL as in SQL Server.
Binary inputs, legacy 8,000-byte truncation, and unbounded expansion remain
outside the qualified contract.

`PIVOT` and `UNPIVOT` have bounded lowerings for derived sources with simple
columns and static `IN` lists of at most 128 values. `PIVOT` lowers to
conditional aggregation and `UNPIVOT` to `UNION ALL`.
An outer `ORDER BY` is preserved by both lowerings. Ordered PIVOT is qualified
across layouts and workers. Ordered UNPIVOT is qualified when the ordering keys
define a total order; ties remain subject to normal SQL ordering semantics.
The bounded `PIVOT(COUNT(*))` form is also accepted; direct-table, join-backed,
dynamic-column, and unbounded forms remain explicitly rejected.
Bounded `CROSS APPLY` over a parenthesized `SELECT` or `VALUES` derived
relation lowers to the existing lateral-join path, including scalar correlated
`VALUES` expressions.
Bounded `OUTER APPLY` over the same derived forms lowers to a left-lateral join
and preserves NULL extension for an empty derived result; scalar correlated
`VALUES` expressions use the same path. Unbounded forms, arbitrary correlated derived `SELECT`
forms, and table-valued APPLY are recognized and rejected with rewrite
guidance rather than being treated as generic syntax failures.
The unordered `STRING_AGG(value, literal_separator)` form is qualified: NULL
values are omitted, empty groups return NULL, and partial workers carry a
mergeable string state bounded to 16 MiB per group. A predicate
`FILTER (WHERE ...)` is also qualified by lowering the predicate to a
NULL-preserving aggregate input before the same mergeable state path. Merge
order is unspecified, matching SQL Server's unordered form. The bounded
`WITHIN GROUP (ORDER BY value [ASC|DESC])` form is also qualified: workers
retain value strings, merge them under a 1,000,000-value/16 MiB per-group
bound, and sort once during finalization. Independent or multiple order keys,
explicit NULL placement, and dynamic separators remain explicitly rejected.
Use `LISTAGG(value, '|' ON OVERFLOW TRUNCATE '...' WITH COUNT) WITHIN GROUP
(ORDER BY priority DESC, value)` to concatenate non-NULL values in order.
The separator must be a literal and defaults to an empty string. The default
overflow policy raises an error above 1 MiB. Truncation can include the
number of omitted values (`WITH COUNT`) or only the marker (`WITHOUT COUNT`).
The ordered aggregate state has a separate size limit. Windowed LISTAGG
is unsupported. See the [function reference](https://kaveon.io/docs/engine/functions)
for runnable examples.

`STRING_AGG(DISTINCT value, literal_separator)` uses an exact
distinct projection over grouping keys and the value before the existing
mergeable state; mixed aggregate lists and expression-valued forms remain
rejected.
The embedded/local CLI planner uses the same bounded aggregate state and
separator validation, so local and server execution share this declared
surface; the same ordered boundary is enforced in both paths.

Ordered `ARRAY_AGG(value ORDER BY key [ASC|DESC] [NULLS FIRST|LAST])`
preserves NULL values and returns a typed array for BOOLEAN, INTEGER, BIGINT,
DECIMAL up to precision 38, DOUBLE, and VARCHAR values and ordering keys. Each
key retains its own direction and NULL placement, including across partial and
distributed merges; there is no fixed 16-key ceiling. `DISTINCT` is supported
when each ordering expression matches the aggregated value. Ties across all
specified keys have unspecified order. Each group is limited to 1,000,000
items and a conservative 16 MiB retained-state estimate; exceeding either
limit fails explicitly rather than truncating the result. Unsupported
item/order types remain unsupported.

- Correlated subqueries beyond the qualified bounded forms: residual
  correlations inside scalar `OFFSET`/`LIMIT` forms, `LIMIT`/set operations
  inside other correlated subqueries, `EXISTS` shapes whose correlation cannot
  be reduced to the supported semi/anti-join keys, and multi-key correlated
  `IN` outside the keyed membership contract are refused by name. Residual
  non-equality predicates are qualified for bounded `EXISTS`/`NOT EXISTS`
  semi/anti joins, including the TPC-H Q21 shape
  (`l2.l_suppkey <> l1.l_suppkey`); this does not establish full TPC-H or
  workload-scale qualification.
- Residual outer joins are supported for the qualified local and distributed
  shapes described above; cross-side residual forms the binder cannot safely
  qualify remain unsupported. General recursive CTE graphs, ordered map and
  JSON comparison also remain unsupported; the documented bounded linear
  integer recursive CTE is supported.
  Column-key `GROUPING SETS`, `CUBE`, and
  `ROLLUP` (including the grand-total `GROUPING SETS (())` form) lower to typed
  `UNION ALL` aggregate branches; grouping metadata
  `GROUPING(column)` and `GROUPING_ID(...)` are materialized for those
  expanded branches. Expansion is bounded at 4,096 aggregate branches so a
  query cannot construct an unbounded UNION plan; CUBE expansions with 16 or
  more keys remain unsupported and are rejected explicitly rather than
  silently treated as a plain `GROUP BY`. SQL Server/ClickHouse modifier
  spellings `GROUP BY a, b WITH ROLLUP` and `GROUP BY a, b WITH CUBE` lower to
  the same explicit branches; `WITH TOTALS` and mixed modifier forms remain
  explicit rejections. The supported forms have tracked parser and execution
  regression cases;
  typed numeric, text, and boolean `ARRAY[...]` literals support `CARDINALITY`,
  `CONTAINS`, `ARRAY_POSITION`, `ARRAY_DISTINCT`, `ARRAY_SORT`,
  `ARRAY_REVERSE`, `ELEMENT_AT`, and positive or negative-stride slices;
  date, timestamp, and decimal arrays are currently qualified for selected
  scalar operations, and `ARRAY_CONCAT`, `ARRAY_APPEND`, `ARRAY_PREPEND`, and
  `ARRAY_REMOVE` preserve nested list, row, and map elements; broader array
  element types and function combinations remain open;
  `APPROX_COUNT_DISTINCT`, `APPROX_PERCENTILE`, and bounded
  `APPROX_MOST_FREQUENT` row aggregation for `BIGINT` and `VARCHAR`, including
  Trino protocol `INTEGER` to `BIGINT` coercion; the
  latter is not answered from `ANALYZE` statistics, and broader exact-result
  type, error, grouped, and distributed qualification remains open.
- Table-creating DDL and general lake-row DML: `CREATE TABLE AS`, `INSERT`,
  `UPDATE`, `DELETE`, `ALTER TABLE ADD/DROP COLUMN`. Catalog DDL registers
  tables that already exist in storage. The separate product transaction API
  accepts a bounded, revisioned metadata-record DML subset, including
  `RETURNING id, revision, document_json` on product creates, updates, upserts,
  and revision-checked deletes; bounded source-copy `INSERT ... SELECT`
  document projections are qualified with or without a literal `id IN (...)`
  filter, with the unfiltered form capped at 1,000 source IDs. Its typed-row facade validates declared primary/unique
  keys and product references, but it is not arbitrary OLTP SQL or general
  constraint DDL.
- Universal cost-based optimization. Native `ANALYZE` persists an immutable
  source-version-bound statistics document with exact metadata, sketches,
  quantiles, and bounded numeric histograms; the planner still falls back
  conservatively when a shape or source lacks a usable summary.
- Dynamic filtering is available for documented join shapes and storage
  predicates: build-side keys are propagated for supported single-key and
  composite-key joins into Parquet, Delta, Iceberg, and object-store readers
  before decode. Exact-result local and distributed regressions cover these
  paths. Broader type/exchange coverage, measured cloud pruning, and
  cross-coordinator snapshot qualification remain open.
- `DATE_DIFF` is supported for fixed units from nanoseconds through weeks and
  for calendar month, quarter, and year boundaries over DATE and all supported
  timestamp units. Month-family differences count complete calendar boundaries
  and preserve the sign for reverse ranges.

## Transaction API boundary

The Engine exposes an authenticated transaction API at `/v1/transaction`.
This is a deliberately bounded product-metadata contract, not a general
purpose row-store protocol.

| Existing operation | Behavior |
|---|---|
| `BEGIN` / `BEGIN TRAN` / `BEGIN TRANSACTION` | Creates an owner-isolated transaction session against the current product snapshot |
| `INSERT` | One or more explicit `(id, document_json)` records into a supported `kaveon.product` family; all rows stage under one transaction commit; bounded `OUTPUT inserted.column` or `OUTPUT inserted.*` is accepted as the `id, revision, document_json` result projection |
| `UPDATE` | Revision-checked replacement of one product document; an optional simple target alias is accepted, `id` and `revision` are required in `WHERE`, and bounded `OUTPUT inserted.column` or `OUTPUT inserted.*` is accepted. A bounded same-kind source form also accepts one aliased product table with `SET target.document_json = source.document_json`, a literal revision, one literal source id plus one or more literal target ids (including a 1,000-id `IN` list), or a target/source identity join paired with a literal target-id list. The same `RETURNING` contract applies; arbitrary joins and source predicates remain rejected. See UPDATE FROM qualification |
| `DELETE` | Revision-checked deletion of one product document; an optional simple target alias is accepted, `id` and `revision` are required in `WHERE`, and bounded `OUTPUT deleted.column` or `OUTPUT deleted.*` is accepted. A bounded same-kind `DELETE FROM target USING source` form also accepts a literal revision, a target-id list capped at 1,000 ids, and one literal source id; the source is owner-checked before the target CAS deletes are staged. Arbitrary `USING` joins remain rejected. |
| `MERGE` | One bounded `VALUES` batch (up to 1,000 source rows), with an optional simple target alias, can update-or-insert, delete-or-insert, matched-update-only, matched-delete-only, unmatched-insert-only, or matched update plus `WHEN NOT MATCHED BY SOURCE THEN DELETE`; matched updates may copy `source.document_json` or assign one bounded string literal, while the by-source update form accepts a literal replacement. Matched-only update/delete clauses may additionally use `source.id = 'literal'` or `source.id IN (...)` to select a bounded subset; the update-or-insert form also accepts that bounded matched filter while still inserting absent source rows; insert-only `WHEN NOT MATCHED` clauses accept the same bounded source filter; with a declared target alias, the equivalent `target.id = 'literal'` or `target.id IN (...)` filter is accepted; excluded source rows are no-ops. The `WHEN NOT MATCHED BY SOURCE` action may also use that bounded target-id equality/`IN` filter during snapshot expansion. All forms lower to owner-checked revision/CAS paths; by-source forms cap expanded affected rows at 1,000; SQL Server's explicit `WHEN NOT MATCHED BY TARGET` spelling is accepted as the same bounded clause. The update-or-insert, matched-update-only, and unmatched-insert-only forms accept `OUTPUT inserted.id|revision|document_json`, `OUTPUT inserted.*`, and bounded `OUTPUT $action`; matched-delete-only, delete-or-insert, and bounded not-matched-by-source delete forms accept `OUTPUT deleted.id|revision|document_json`; mixed by-source action batches also accept `OUTPUT inserted.id|revision|document_json`. Deleted documents are captured from the pinned pre-delete snapshot, including staged replacements. Delete-or-insert `inserted` output returns only inserted/update actions and `deleted` output returns only deleted/update actions; no-op source rows produce no output row. Mixed pseudo-table projections reject `MERGE OUTPUT`. General search predicates, other target-column predicates, and arbitrary assignments remain rejected. See MERGE qualification, MERGE OUTPUT qualification, predicate qualification, filtered update-or-insert qualification, and by-source update qualification |

The bounded `MERGE` surface also qualifies a literal source-id filter on a
matched `DELETE` paired with `WHEN NOT MATCHED THEN INSERT`; selected existing
rows delete, excluded rows no-op, and absent source rows insert through the
same pinned revision/CAS path. Its `OUTPUT deleted.*` and bounded `OUTPUT
$action` projections are also qualified.
| `COMMIT` / `COMMIT TRAN` / `COMMIT TRANSACTION` | Publishes a prepared immutable catalog snapshot through the configured product store |
| `ROLLBACK` / `ROLLBACK TRAN` / `ROLLBACK TRANSACTION` | Discards the session without publishing its staged changes |
| `SAVEPOINT name` | Captures the staged product write set inside the transaction |
| `ROLLBACK TO SAVEPOINT name` | Restores the staged write set while retaining the savepoint |
| `RELEASE SAVEPOINT name` | Removes a savepoint without changing staged writes |

Each request carries one statement and a transaction ID after `BEGIN`. Product
operations are authenticated, owner-isolated, revision-checked, and limited to
the supported product families. The `kaveon.product.typed_rows` facade also
supports revisioned typed-row create/update/delete with owner isolation,
replay-safe `ON CONFLICT DO NOTHING`, and bounded
`ON CONFLICT (id) DO UPDATE SET document_json = excluded.document_json` upserts
that preserve the declared table identity. A bounded literal `document_json`
assignment (including `CAST(literal AS JSON)`) is accepted on the conflict path;
new rows still use the `VALUES` document. Arbitrary typed schemas and
assignments remain outside this contract. Multi-row `VALUES` are expanded into bounded
typed commands and committed atomically. Unbounded or cross-kind source-backed
`INSERT ... SELECT`, general `ON CONFLICT` actions, transaction
modifiers, arbitrary user tables, and lake-table DML are rejected explicitly.
The bounded same-kind `UPDATE ... FROM` form also accepts
`SET target.document_json = CAST(source.document_json AS JSON)` when its
existing literal revision/source-id or identity-join boundary is satisfied;
the cast is syntax-only and arbitrary source expressions remain rejected. See
UPDATE FROM qualification.
The bounded source-backed `INSERT ... SELECT` form likewise accepts
`CAST(document_json AS JSON)` for its direct document projection and retains
the same source snapshot and conflict/CAS behavior; arbitrary projections
remain rejected. See source-copy qualification.
The qualified `MERGE` form is intentionally narrow: one target product table
with an optional simple alias, one source `VALUES` batch of at most 1,000 rows aliased as
`(id, document_json)`, an equality
join on the target qualifier's `id` and `source.id`, and one of the qualified
matched-update (from the source document or one string literal)/not-matched-insert, matched-delete/not-matched-insert,
matched-update-only, matched-delete-only, or unmatched-insert-only forms.
For an unaliased target, the base table name is the only accepted qualifier.
Matched updates and not-matched inserts may also use the direct typed source assignment
`CAST(source.document_json AS JSON)`; this is syntax-only and does not permit
arbitrary JSON expressions or non-direct casts. This remains a bounded product
transaction API feature, separate from Engine lake-row DML; see the product
transaction tests for its execution contract.
Source scans, non-id predicates, arbitrary assignments, and other `MERGE` clause
orderings remain rejected. `OUTPUT inserted.id`, `OUTPUT inserted.revision`,
`OUTPUT inserted.document_json`, and `OUTPUT inserted.*` are accepted on the
update-or-insert, delete-or-insert, matched-update-only, and unmatched-insert-only
forms. Bounded `OUTPUT $action` is also accepted for a resolved action label.
Matched-delete-only and delete-or-insert forms accept `OUTPUT deleted.id`,
`OUTPUT deleted.revision`, and `OUTPUT deleted.document_json`; bounded
not-matched-by-source deletes accept the same deleted projection, while mixed
by-source action batches accept the corresponding inserted projection. Deleted
documents are captured from the pinned pre-delete snapshot, including staged
replacements, and delete-or-insert output is filtered by action from the ordered
staged write set. Mixed pseudo-table projections reject `OUTPUT` before staging.
Product `RETURNING id, revision`, `RETURNING *` (the stable
`id`/`revision`/`document_json` contract), and staged `document_json` projections on
creates, updates, upserts, and deletes are evaluated from the revision/CAS
write set. Product inserts
also support the bounded `ON CONFLICT DO NOTHING`
form, with an optional conflict target of `id`; a duplicate is a transaction-
local no-op that can still be committed. `RETURNING id, revision, document_json`
on this form returns the inserted row and returns an empty result for a
duplicate. They also support the bounded
`ON CONFLICT (id) DO UPDATE SET document_json = excluded.document_json` form,
or the bounded literal/`CAST(literal AS JSON)` conflict assignment; an existing
owned record is updated with revision CAS, while a missing record is created.
The conventional `<product_table>_pkey` named target is accepted as the same
identity target; other named constraints, conflict predicates, arbitrary
assignments, and arbitrary conflict targets remain rejected. Literal conflict
assignments are limited to `VALUES` inserts, not source-backed `INSERT ... SELECT`.
Statement execution and the
authenticated product transaction endpoint accept typed positional (`$1`, `?`)
and named (`:name`) scalar or JSON-array parameters through the HTTP API; values
are bound before parsing/planning and are never interpolated into SQL. Missing
or extra positional and named values fail before execution. Nested arrays and
null array elements lower to typed
`ARRAY[...]` expressions; JSON objects with string keys lower to typed `MAP`
values (duplicate keys and malformed values are rejected before planning).
The SQL statement adapter also accepts scalar and `ARRAY[...]` `EXECUTE name USING`
values carried by
`the prepared-statement request header`, including validated `DATE 'YYYY-MM-DD'` literals
that remain text until the target column's Date32 coercion. Compound values
are still limited to the supported array forms. The raw SQL statement route
also accepts owner-scoped SQL `PREPARE name FROM ...`, `EXECUTE name`, and
`DEALLOCATE PREPARE name`; prepared SQL still passes through the normal parser
and typed binder. `SHOW SESSION` on that route returns the Engine's supported
session settings (`query_memory_limit_bytes`, `admission_wait_seconds`,
`result_cache`, `approximate`, and `use_statistics`) in the tabular
metadata shape. `SHOW SESSION LIKE 'pattern'` applies the same wildcard
filtering to session settings. `SHOW FUNCTIONS` and `SHOW FUNCTIONS LIKE 'pattern'` return
the Engine's supported scalar and aggregate function metadata in the SQL interface's
standard six-column shape. Compound values beyond arrays,
timestamps, intervals, and the complete prepare/describe/bind wire lifecycle
remain explicitly unsupported. `EXECUTE IMMEDIATE 'sql' USING ...` is supported
for a quoted SQL literal with the same typed binder. `USE catalog.schema` and
`USE schema` emit the session-update response headers.
The product transaction API does not provide general row-level indexes,
foreign-key enforcement, or recovery semantics beyond its documented
contract.

## CLI metadata surface

The native CLI provides metadata commands over the Engine HTTP API:
`SHOW CATALOGS`, `SHOW SCHEMAS [IN catalog]`, `SHOW TABLES [IN schema]`,
`SHOW COLUMNS FROM table`, `DESCRIBE table`, `USE [catalog.]schema`, and
single-quoted `LIKE` filters. These commands resolve catalog definitions and
are Engine metadata operations, not a general external database system catalog.
The coordinator answers the same `SHOW` and `DESCRIBE` statements on
`POST /v1/statement`, and `kaveon catalog|schema|table …` submits the catalog
DDL from the command line ([CLI guide](../guides/engine-cli.md#catalog-administration)).
The CLI currently exposes its native HTTP-backed command surface.

Every metadata statement is answered for the session's identity against
the catalogs it was granted ([catalog access](../engine/governance.md#catalog-access)):
`SHOW CATALOGS` lists granted catalogs; `SHOW SCHEMAS`, `SHOW TABLES`,
`DESCRIBE`, `SHOW CREATE TABLE`, `SHOW STATS FOR` and `DESCRIBE DETAIL`
on an ungranted catalog answer `catalog 'x' not found`, the same text
and code as for a catalog that does not exist; a table reference in a
query fails at bind the same way. There is no `information_schema` in the
Engine today; when one is added it is subject to the same projection —
it lists what the caller may see, never an administrator's view of hidden
objects.

Unsupported syntax should be treated as unsupported even if the upstream SQL
parser accepts it. The executable contract is the intersection of parsing,
logical planning, and physical operator construction.

## Current execution semantics

`POST /v1/statement` returns synchronously and materializes the root result before JSON serialization unless the client requests paged delivery. A statement is admitted through the memory admission queue, bound against the catalog, and, where the stage planner can express the shape, run as dependency-gated stages with versioned worker fragments and streamed Arrow IPC exchanges; otherwise the coordinator runs it and records why (`execution.detail`). A statement whose normalized text, catalog snapshot, pinned Delta versions and time zone match a cached result is served from the coordinator's result cache unless the request sets `settings.result_cache = false`. Query IDs identify retained records; cancellation removes a queued statement or propagates to active worker tasks; history is retained in a bounded local coordinator journal. Native `ANALYZE` returns the qualified table and exact row count; capability discovery reports it only when the coordinator has a durable product-catalog authority configured. Historical TPC-H and ClickBench reports are local qualification artifacts, not current release claims. The repository qualification guide contains repeatable procedures; public claims follow the scope in the [Engine qualification summary](../engine/qualification-evidence.md).

The result cache is an analytical execution cache, not the source of truth for
product state. It stores complete finished coordinator results with bounded
byte, TTL, and LRU eviction; paged responses are not cached, workers do not
retain a second result copy, and administrators can clear it. KaveonDB
transaction commits and replays invalidate affected analytical entries, while
revision/CAS state remains authoritative. Repeated analytical reads are faster
without allowing a stale result to change transactional visibility or commit
semantics.

See [Architecture](../../ARCHITECTURE.md), [HTTP API](api.md), and
[Operations and troubleshooting](../operations-troubleshooting.md).
