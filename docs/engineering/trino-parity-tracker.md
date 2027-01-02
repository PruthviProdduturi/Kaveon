# Kaveon–Trino parity tracker

This is the current capability matrix for Kaveon's distributed SQL runtime and
Trino-compatible SQL surface. It is a reviewed snapshot, not a session log.
Implementation history lives in Git; reproducible measurements live under
`docs/qualification/`. A row is **Qualified** only when its stated acceptance
evidence passes against exact-result references.

The authoritative T-SQL read corpus currently contains 201 unique cases; the
validator checks this count against the corpus and its engine commit pin. The
corpus qualification pin is `e76231d8` (the qualification commit),
which includes strict invariant SQL Server `PARSE`
and SQL Server's configurable-datefirst week
numbering and fixed-offset
`DATEPART(tzoffset, ...)` slice alongside the existing scalar aliases.
The pin also includes SQL Server's `ATN2` scalar alias
conversion (`dd mon yyyy hh:mi:ss:mmm`) and the `%i`/`%u` `FORMATMESSAGE`
qualification.

The newest bounded T-SQL temporal slice qualifies SQL Server's
`DATEPART(dw|weekday|w)` numbering for `DATEFIRST 1..7` in both local and
three-worker execution. The selected value is lowered into the immutable
plan; invalid values remain fail-closed. Evidence:
`docs/qualification/track2-tsql-datefirst-custom-2026-11-03.md`.

The authoritative corpus also includes the partitioned `PERCENT_RANK()` and
`CUME_DIST()` window forms. Their exact local/three-worker evidence is the
existing `distributed_partitioned_window_percent_rank_and_cume_dist_match_local`
gate; dynamic frames and unsupported argument clauses remain outside the
bounded contract.

The same corpus now records partitioned `RANK()`, `DENSE_RANK()`, and literal
`NTILE(n)` windows. Their exact distributed evidence is retained in the
partitioned rank/peer-tie and NTILE differential gates; ties, NULL ordering,
and bucket assignment remain governed by the explicit window ordering.

Bounded partitioned value windows (`LAG`, `LEAD`, `FIRST_VALUE`, `LAST_VALUE`,
and `NTH_VALUE`) are also corpus-qualified. Exact local/three-worker evidence
covers explicit partition/order specifications and bounded `ROWS` frames;
dynamic frames and modifier combinations outside the existing value-window
contract remain rejected.

The corpus also records partitioned `ROW_NUMBER()` and a bounded partitioned
`SUM(...)` `ROWS` frame, backed by their existing exact distributed window gates.

The same T-SQL temporal lane now qualifies `DATEPART(tzoffset, value)` for
fixed-offset timestamp values, returning signed offset minutes and rejecting
naive or named zones. Evidence:
`docs/qualification/track2-tsql-datepart-tzoffset-2026-11-03.md`.

The corresponding `DATENAME(tzoffset, value)` form is also qualified for
fixed-offset timestamp values, returning signed `+HH:MM`/`-HH:MM` text with
NULL propagation and fail-closed rejection of naive or named zones. Local and
three-worker exact-result evidence is recorded in
`docs/qualification/track2-tsql-datename-tzoffset-2026-11-03.md`.

Bounded SQL Server/Fabric `CAST` and `TRY_CAST` to `TIME` now accept UTF-8
text and existing Arrow time values at microsecond precision. Strict casts
reject malformed values while `TRY_CAST` returns typed NULL. Local and
three-worker exact-result evidence is recorded in
`docs/qualification/track2-tsql-time-cast-2026-11-03.md`.

SQL Server `CONVERT`/`TRY_CONVERT` to `TIME` additionally qualifies styles
`8`/`108` (`HH:MM:SS`) and `114` (`HH:MM:SS:mmm`) for text expressions, with
strict errors and safe typed NULLs on malformed values. Evidence:
`docs/qualification/track2-tsql-convert-time-styles-2026-11-03.md`.

Fixed-duration SQL Server `DATEADD` over microsecond `TIME` values now wraps
at midnight for hour through microsecond units. Calendar and nanosecond
offsets remain outside the contract. Evidence:
`docs/qualification/track2-tsql-time-dateadd-2026-11-03.md`.

The bounded `TRY_PARSE` lane now also qualifies invariant fixed-offset
`DATETIMEOFFSET` inputs. Values normalize to a UTC instant with a `+00:00`
timezone marker; invalid and NULL inputs remain NULL. Evidence:
`docs/qualification/track2-tsql-try-parse-2026-10-29.md`.

The same invariant `TRY_PARSE` lane now qualifies `TIME` inputs through the
existing microsecond-precision `TRY_CAST_TIME` path. Malformed and NULL values
return typed NULL; culture-aware `USING` forms remain rejected. Evidence:
`docs/qualification/track2-tsql-try-parse-time-2026-11-03.md`.

Strict SQL Server `PARSE(value AS type)` now qualifies the same invariant
numeric and temporal target boundary through the strict cast path. Culture-
aware `USING` forms remain rejected, and exact local/three-worker evidence is
recorded in `docs/qualification/track2-tsql-parse-invariant-2026-11-04.md`.

The strict unstyled `CONVERT(DATETIMEOFFSET, value)` lane uses the same
fixed-offset parser, rejects malformed non-NULL values, and has local and
three-worker evidence in
`docs/qualification/track2-tsql-convert-datetimeoffset-2026-11-03.md`.

The `week|wk|ww` aliases now use SQL Server's week-one rule for the selected
`DATEFIRST` value. Evidence:
`docs/qualification/track2-tsql-datepart-week-2026-11-03.md`.

The newest bounded numeric read slice qualifies SQL Server/Fabric `LOG`,
two-argument `LOG`, `LOG10`, and `EXP` over finite numeric inputs in both local
and three-worker execution. Evidence:
`docs/qualification/track2-tsql-log-exp-2026-11-03.md`.

The next bounded numeric slice qualifies
`TRY_CONVERT(DECIMAL(p,s), expression)` for valid values, malformed text, NULL,
and decimal overflow. It reuses the typed decimal safe-cast path and returns
typed NULL on conversion failure in local and three-worker execution. Evidence:
`docs/qualification/track2-tsql-try-convert-decimal-2026-11-04.md`.

The equivalent SQL Server `TRY_CAST(expression AS DECIMAL(p,s))` spelling is
also qualified on the same typed safe-cast path, including malformed and
overflowing values returning typed NULL. Evidence:
`docs/qualification/track2-tsql-try-cast-decimal-2026-11-04.md`.

The strict companion `CONVERT(DECIMAL(p,s), expression)` qualifies the same
bounded precision/scale path for valid inputs and preserves statement failure
on malformed values. It is covered by the same local and three-worker
differential evidence.

Invariant `TRY_PARSE(value AS DECIMAL(p,s))` now qualifies the same bounded
precision/scale and NULL-on-error behavior across local and three-worker
execution; culture-aware `USING` forms remain rejected. Evidence:
`docs/qualification/track2-tsql-parse-invariant-2026-11-04.md`.

The historical source/build gate record is retained in
`docs/qualification/track1-track2-workspace-2026-10-19.md`; the earlier CI and
release workflow record remains in `docs/qualification/track1-track2-ci-gates-2026-10-17.md`.
The historical release-readiness snapshot is in
`docs/qualification/release-readiness-2026-10-20.md`.
The fast bounded server suite remains 470/470 with the long-running
`differential_tests` module excluded. At qualification commit `ce7c58c6`,
the SQL crate all-targets suite was 378/378. The superseded scoped server
record at `6b15ac7d` reported 705/705; the current workspace-wide run at
`289d664e` reports 714/714 and is authoritative. The complete current run is
recorded in `docs/qualification/track0-workspace-gate-2026-11-03.md`; the
scoped provenance remains in
`docs/qualification/track1-server-suite-2026-11-03.md`. The current server
gate is recorded in `docs/qualification/track1-server-suite-2026-11-22.md`
with 720/720 tests passing. The earlier 717/717 and 675/675
run in `track1-server-suite-2026-11-02.md` and the 611/611 release-binary
record remain historical
(`docs/qualification/server-suite-release-2026-10-20.md`).
The same qualification record now includes a clean workspace-wide
`cargo clippy --workspace --all-targets -- -D warnings` run.
The current cloud start precondition is recorded in
`docs/qualification/track1-cloud-precondition-2026-10-19.md`.
The latest subscription-state check is in
`docs/qualification/cloud-precondition-current-2026-10-20.md`.

Cloud/AKS wording in older matrix rows is historical qualification evidence,
not a statement about the current deployment. Re-run the linked wire or fault
gate before describing an AKS image as current; local qualification remains
the active baseline when no cloud evidence is available.

The local optimizer contract was re-run on 2026-10-29: 86/86 planner tests
passed, including bounded four-to-eight-way join reordering, broadcast
admission, filter propagation, decorrelation, and fail-closed unsupported
shapes. This is local evidence only; cloud/deployed endurance remains open
(`docs/qualification/track1-optimizer-local-suite-2026-10-29.md`).
Physical plan display now adds conservative child-input estimate lineage for
joins, semi/anti joins, unary operators, and set operations; it deliberately
does not claim post-filter or post-aggregate output estimates. `TopN`, `LIMIT`,
and `OFFSET` additionally expose conservative bounded output caps, while
row-preserving `Filter`, `Project`, `Sort`, and `Window` nodes propagate a
child upper bound. Joins and set operations expose safe product/sum/minimum/
left-input caps without estimating predicate selectivity. Evidence:
`docs/qualification/track3-plan-estimate-lineage-2026-10-29.md`.
Finished query rows are now also attributed through directly connected
`Window`/`Project`/`Sort` chains and the first directly reached cardinality
boundary (`Filter`, `Limit`, `Offset`, `TopN`, aggregate variants, `Distinct`,
joins, `Unnest`, or `Union`/`Intersect`/`Except`) with an explicit
`derived_row_preserving` scope. A boundary's input is not labeled with
post-operation rows, and propagation stops at unrelated operators. This is
bounded diagnostic evidence, not full operator telemetry:
`docs/qualification/track3-row-preserving-actuals-2026-11-03.md`.
Live distributed stage publication also preserves the planner's operator and
estimate metadata for the running estimate endpoint, without inferring row
counts (`docs/qualification/track3-live-stage-estimate-metadata-2026-11-03.md`).
Scan diagnostics now retain exact reader boundaries for selected rows, emitted
rows, decoder-filter rows examined/admitted, and optional admitted/ examined
`filter_selectivity` (`admitted / examined`); this is still scan-only evidence and does not claim
intermediate join, aggregate, window, or sort rows
(`docs/qualification/track3-scan-emitted-row-diagnostics-2026-11-03.md`).

The latest SQL compatibility increments are corrected calendar-width and
custom-origin `DATE_BUCKET` semantics, including typed timestamp origins for
calendar buckets, alongside the subsecond timestamp
units, the qualified literal/row-local `EOMONTH` month-offset form, and the
full bounded literal/runtime `CONVERT(DATE, ..., style)` set
(`0`, `1`, `23`, `101`–`112` where defined, `20`, `21`, `120`, `121`, and
`126`), plus `CONCAT` and the bounded fixed-offset `AT TIME ZONE` form, all qualified in the current
three-worker differential gates. `DATETIME2FROMPARTS` precision 4–6 remains
qualified in `0e8441d0` with microsecond arithmetic (precision 7 remains an
explicit rejection because the engine stores microseconds). It follows the
qualified ISO-week alias slice (`DATEPART`/`DATENAME` with `iso_week`, `isowk`,
and `isoww`) in `73eeb842`, plus the earlier bounded date-construction slices.
Planner, executor, and focused three-worker differential evidence are recorded in
`docs/qualification/track2-tsql-date-bucket-week-2026-10-30.md` and
`docs/qualification/track2-tsql-date-bucket-width-origin-2026-11-03.md`,
`docs/qualification/track2-tsql-eomonth-offset-2026-11-03.md`,
`docs/qualification/track2-tsql-date-convert-runtime-styles-2026-10-29.md`,
the versioned 201-case corpus. The bounded date-construction qualifications
are recorded in the corresponding `track2-tsql-*` documents, including
`track2-tsql-datetimeoffsetfromparts-2026-10-29.md` and
`track2-tsql-datepart-aliases-2026-10-29.md`.
The versioned T-SQL corpus is the authoritative
`engine/qualification/fixtures/tsql-read-compatibility-corpus-2026-10-28.json`, with the
corpus pinned at `e76231d8`;
later
changes must update the pin only after the declared tests and qualification
evidence pass.

The width/origin qualification supersedes the earlier date-bucket note for
calendar normalization; `docs/qualification/track2-tsql-date-bucket-week-2026-10-30.md`
remains the record for the added week unit.

The corpus currently contains 201 bounded T-SQL read cases, including the
SQL Server `OFFSET ... FETCH NEXT` pagination form with deterministic ordering,
the qualified unordered literal-separator `STRING_AGG` slice, exact
`STRING_AGG(DISTINCT ...)` through a distinct projection, the NULL-preserving
`FILTER (WHERE ...)` form, and ascending/descending value-ordered
`WITHIN GROUP` forms (`docs/qualification/track2-tsql-string-agg-within-group-2026-11-02.md`);
the distinct form's exact local/grouped and three-worker differential evidence
is recorded in `docs/qualification/track2-tsql-string-agg-distinct-2026-11-03.md`;
the embedded/local CLI planner now uses the same qualified bounded
`STRING_AGG` state and separator checks as the server path. SQL-standard/Trino
`LISTAGG` now reuses that bounded state for a literal separator (or an empty
default separator) with one value-order key; overflow clauses and other
unbounded forms remain explicit rejections (local and distributed evidence:
`docs/qualification/track2-tsql-listagg-2026-11-03.md`).
The embedded/local CLI planner also uses the same qualified bounded
`STRING_AGG` state and separator checks as the server path (local evidence:
`docs/qualification/track2-tsql-string-agg-local-cli-2026-10-30.md`);
the SQL Server `DATETRUNC` alias qualified through `DATE_TRUNC`, and the JSON
corpus remains the authoritative case list. `DATETRUNC` evidence is retained
in `docs/qualification/track2-tsql-datetrunc-2026-10-30.md`.
The newest bounded T-SQL case is the `YEAR`/`MONTH`/`DAY` date-part alias
slice, qualified through the existing typed `DATE_PART` path in
`docs/qualification/track2-tsql-date-part-aliases-2026-11-03.md`.
The preceding bounded T-SQL case is `FORMATMESSAGE` with literal templates,
positional `%s`, `%d`, `%i`, `%u`, and escaped `%%` tokens. Null propagation
and explicit rejection of width, precision, locale, and message-ID forms are
covered by the local evaluator and three-worker differential gate.
`COUNT_BIG(DISTINCT ...)` now shares the exact distinct-count state path with
`COUNT(DISTINCT ...)` and is covered by the planner and distributed corpus.
Bounded derived-source `PIVOT(COUNT_BIG(*))` uses the same conditional
aggregation lowering as `COUNT(*)` and is covered by the same corpus gate.
The derived-source `PIVOT(COUNT(*))` case is now explicitly covered by the
three-worker differential as a canonical row multiset, closing the prior
planner-only boundary for that SQL Server spelling.
Expression-valued `PIVOT(COUNT_BIG(value))` preserves NULL-exclusion semantics
instead of rewriting the expression to a row count.
qualified `DATENAME` day-of-year aliases (`DOY`, `DY`, and `Y`) and
`DATEPART` week/quarter aliases (`WK`, `WW`, `QQ`, and `Q`) plus timestamp
subsecond aliases (`MS`, `MCS`, `US`, and `NS`). Runtime text-column
`DATENAME` millisecond, microsecond, and nanosecond parts are also qualified
for typed timestamp expressions; the nanosecond result follows the Engine's
microsecond precision contract (`docs/qualification/track2-tsql-datename-subsecond-2026-11-04.md`).
`TRY_CONVERT(DATE, ..., 0|1|23|101|102|103|104|105|106|107|110|111|112|20|21|120|121|126)` is also qualified across the distributed
Parquet differential (`docs/qualification/track2-tsql-convert-runtime-styles-2026-10-29.md`).
Runtime text-column timestamp conversion now has local vectorized evaluator
coverage for ISO styles `20`, `21`, `120`, `121`, and `126`, plus date-only
styles `0`, `1`, `23`, `101`, `102`, `103`, `104`, `105`, `106`, `107`, `110`,
`111`, and `112`, plus runtime style `113` (`dd mon yyyy hh:mi:ss:mmm`);
all nineteen style boundaries have exact three-worker differential evidence
(`docs/qualification/track2-tsql-runtime-timestamp-date-styles-2026-11-03.md`).
Temporal `FORMAT` now shares the vectorized `TO_CHAR` path for invariant date
patterns, and `DATE_FORMAT`/`TO_CHAR` honor their supplied pattern rather than
falling back to a fixed ISO rendering
(`docs/qualification/track2-tsql-format-temporal-2026-10-29.md`).
The same bounded slice now qualifies SQL Server `ASCII`, `UNICODE`, and
`CHAR`: ASCII returns NULL for a non-ASCII leading scalar, UNICODE returns the
leading Unicode scalar, and CHAR accepts only integer byte values from 0
through 255. These semantics are deliberately locale-independent and are
qualified locally and across three workers in
`docs/qualification/track2-tsql-character-code-2026-10-29.md`.

The bounded product DML contract now also returns staged `document_json` on
create/update/upsert and revision-checked DELETE statements, including the
typed-row facade. Bounded source-copy `INSERT ... SELECT` document projections
are qualified with or without a literal `id IN (...)` filter; the unfiltered
form remains capped at 1,000 source IDs. General unbounded scans and lake-table
DML remain rejected. Evidence:
`docs/qualification/track2-native-dml-insert-select-source-2026-10-28.md` and
`track2-native-dml-returning-document-2026-10-29.md`. Arbitrary expressions and
lake-table DML remain open.
The bounded SQL Server `MERGE` update-or-insert, delete-or-insert,
matched-update-only, and unmatched-insert-only forms also accept `OUTPUT inserted.id|revision|document_json`
and `OUTPUT inserted.*`, while matched-delete-only accepts
`OUTPUT deleted.id|revision`, returning rows in source order from the staged CAS
snapshot; unmatched source rows are no-ops and produce no output row.
Delete-or-insert now qualifies action-aware `MERGE OUTPUT`: `inserted` returns
inserted/update actions and `deleted` returns deleted/update actions from the
ordered staged write set. Not-matched-by-source delete forms also qualify
`OUTPUT deleted.id|revision`, and mixed action batches qualify the corresponding
`inserted.id|revision|document_json`; bounded `$action` output returns the
resolved `INSERT`/`UPDATE`/`DELETE` label for each staged action. Deleted documents are captured from the
pinned pre-delete snapshot, including staged replacements, while mixed
pseudo-table projections remain rejected. Evidence is in
`docs/qualification/track2-tsql-merge-output-2026-11-03.md`.
The bounded update-or-insert MERGE form also accepts a literal matched
`source.id`/qualified `target.id` equality or `IN` filter: existing rows
outside the filter are no-ops while absent source rows still insert. Evidence:
`docs/qualification/track2-tsql-merge-filtered-update-insert-2026-11-04.md`.
The same bounded matched filter now qualifies delete-or-insert: selected
existing rows are revision-CAS deleted, excluded existing rows are no-ops, and
absent source rows are created. Evidence:
`docs/qualification/track2-tsql-merge-filtered-delete-insert-2026-11-04.md`.

The current T-SQL corpus is 201 cases (the implementation pin is updated after
the qualification commit): the latest additions are `CONCAT_WS` with
SQL Server NULL-skipping separator semantics, `CONCAT` with NULL-as-empty
arguments, directional/BOTH-mode `TRIM` character sets, and `CHOOSE` lowered to a
null-preserving one-based CASE, each with
a focused three-worker differential. The `CONCAT` evidence is retained in
`docs/qualification/track2-tsql-concat-2026-10-29.md`.
The current revision also qualifies `CONVERT(VARCHAR, expression)` and
`TRY_CONVERT(VARCHAR, expression)` for Engine UTF-8 text output, together with
`TRY_CAST(expression AS VARCHAR)`. Unbounded `NVARCHAR` now maps to the same
UTF-8 target and has exact local/three-worker differential coverage. Sized
`VARCHAR(n)`, `NVARCHAR(n)`, and `CHAR(n)` now use the bounded UTF-8 scalar
contract: variable-width forms truncate, while `CHAR` truncates and pads with
U+0020; NULLs remain NULL. Length, code-page, binary-style, and locale-specific
formatting remain outside the contract, and styled sized-text `CONVERT` is
rejected explicitly. Evidence:
`docs/qualification/track2-tsql-sized-text-casts-2026-11-03.md`.
The latest three cases qualify bounded SQL Server scalar math (`ABS`,
`CEILING`, `FLOOR`, `SIGN`, `SQRT`, and `POWER`) plus Unicode text transforms (`UPPER`, `LOWER`, and
`REPLACE`) through the same vectorized local/three-worker path.
The bounded SQL Server/Fabric `GREATEST` and `LEAST` numeric spellings now
have exact local/three-worker evidence for non-null numeric arguments;
cross-dialect NULL semantics remain explicitly outside the claim
(`docs/qualification/track2-tsql-greatest-least-2026-11-03.md`).
`SUBSTRING` now also lowers from its dedicated SQL AST form and is covered by
the exact distributed corpus with Unicode-safe character offsets.
`POSITION(needle IN haystack)` now lowers from its dedicated AST form with the
SQL argument order and one-based Unicode semantics; evidence is recorded in
`docs/qualification/track2-position-2026-10-29.md`.
The corpus also qualifies `STRING_ESCAPE(value, 'json')` and bounded
`QUOTENAME` identifier quoting (square brackets or double quotes, with the
128-character SQL Server limit); evidence is retained in
`docs/qualification/track2-tsql-string-escape-2026-10-29.md` and
`docs/qualification/track2-tsql-quotename-2026-10-29.md`.
The result boundary also preserves Arrow `Utf8View` as logical text for direct
rows, nested values, and map keys; the hash-join path likewise matches
`Utf8View` keys while retaining SQL NULL non-matching semantics. This is
required for chart dimensions and keyed consumers and is qualified in
`docs/qualification/track5-utf8view-result-serialization-2026-11-02.md`.
The scalar `REVERSE` path also accepts `Utf8View` input, preserves NULLs, and
returns ordinary `VARCHAR`; the focused executor evidence is in
`docs/qualification/track2-utf8view-reverse-2026-11-03.md`.
The SQL Server `REPLICATE` spelling is also qualified through the bounded
Unicode `REPEAT` path for non-negative integer-literal or bounded row-local
BIGINT expressions (including arithmetic and casts); negative counts return
NULL, while binary and truncation semantics remain outside the contract. Focused evidence is retained in
`docs/qualification/track2-tsql-replicate-2026-10-29.md`.
Literal `CONVERT(DATE, ..., style)` styles `0`, `1`, `23`, `101`, `102`, `103`,
`104`, `105`, `106`, `107`, `110`, `111`, `112`, `20`, `21`, `120`, `121`, and
`126` also have exact three-worker evidence in
`docs/qualification/track2-tsql-convert-date-literals-2026-10-29.md`.
The `CHOOSE` evidence is retained in
`docs/qualification/track2-tsql-choose-2026-10-29.md`.

## Owner execution target — 2026-10-21

The competitive goal is measured against a fixed corpus, not a blanket claim
that one engine is faster for every workload. For the matched ClickBench
corpus, Kaveon must retain exact result parity for every statement and close
the current high-cardinality aggregate gap before a performance win is
claimed. The current evidence has 28/43 shared result hashes; all 43
statements have hashes, while the other 15 have byte differences that include
unordered-tie output and type/rendering differences requiring an explicit
canonical comparison. The long grouped URL queries remain behind Trino; the
qualified same-host ClickHouse controls remain q33 **4.552 s** and q35
**6.316 s**. Those are the release
targets for the next optimization round, with correctness, bounded memory,
spill cleanup, cancellation, and repeatability as hard gates.

The first bounded step is now implemented: canonical binary grouped-state
partitions are built directly instead of using row-index builders plus Arrow
`take`, with exact NULL/routing coverage in
`docs/qualification/track1-encoded-grouped-partition-build-2026-10-23.md`.
The remaining implementation boundary is the full final grouped-state
exchange: avoid materialising intermediate Arrow binary batches while
preserving checksums, retries, memory accounting, cancellation, and the exact
fallback path. Until a new paired run closes those gates, Kaveon is not
described as a Trino or ClickHouse replacement. Cloud qualification is also
blocked by the disabled ADLS account and is tracked separately from local
engine work.

## Status vocabulary

- **Qualified** — the declared acceptance test passes and its evidence is retained.
- **Implemented** — code and focused tests pass, but the deployment or workload gate is open.
- **Partial** — a useful slice exists, with a defined boundary still open.
- **Missing** — no supported implementation exists.

## Track 1 — distributed SQL execution

The T-SQL row's older session-prefix wording is superseded for `DATEFIRST`:
values `1..7` are now qualified by the custom-datefirst record above; only
out-of-range or malformed values remain rejected.

The newest bounded text slice adds SQL Server `SOUNDEX` and `DIFFERENCE` with
explicit ASCII-only and NULL semantics; local evaluator and three-worker
differential evidence is recorded in
`docs/qualification/track2-tsql-soundex-difference-2026-11-03.md`.

The final grouped-aggregate merge now chooses a bounded 16–256-way recursive
fanout from encoded spill bytes and the active query memory limit instead of
using one fixed fanout. This is qualified for the local bounded-memory spill
path in `docs/qualification/track1-adaptive-final-merge-fanout-2026-11-03.md`;
deployed high-cardinality workload and cloud endurance qualification remain
open.

Join secondary splits use the same bounded byte-aware approach for measured
multi-key hot buckets, preserving the same salt and fanout on both inputs;
local alignment and depth-cap evidence is recorded in
`docs/qualification/track1-adaptive-join-fanout-2026-11-03.md`.

The current `dev` source (`030726b75e74fd3175e280c2ed1a7efe9ab76415`) was
rebuilt as a Windows release binary and replayed against the pinned local
Trino 483 image. The run covered all 138 populated fixture files, 5,248 cases
per round, eight clients, and three rounds: 15,684 exact comparisons, 27
declared-extension comparisons, and 33 unexpected mismatches. The two
`approx_most_frequent` signatures added in the current corpus now have exact
Trino probes. Signature coverage is 703 exact, 22 invariant contracts, zero
failed, and 83 unprobed out of 808. The 11 remaining mismatch cases per round
are ten malformed-input error identities (Kaveon returns a typed
`INVALID_FUNCTION_ARGUMENT`; Trino 483 returns `GENERIC_INTERNAL_ERROR`) and
one geography precision case. All 20 random-function contracts passed 256
samples per signature. The comparator deliberately does not count a Trino
`INTERNAL_ERROR` as a parity pass, even if Kaveon emits the same identity;
converting Kaveon's typed diagnostics to that reference failure would not
close the gate. This is bounded local evidence, not complete SQL
compatibility or a performance/reliability claim. See the [current-dev full
replay receipt](evidence/trino-current-dev-full-replay-2027-01-02.json) and
[competitive qualification handoff](engine-competitive-qualification-handoff.md).

Since that replay, `geometry_to_bing_tiles(geometry, integer)` was implemented
for the native Point, MultiPoint, LineString and Polygon shapes. Focused vectors
cover point, multipoint, line, polygon-with-hole, tile-boundary, empty and NULL
behavior; a two-worker server test verifies `array(BingTile)` serialization.
The full 808-signature census above predates this change and has not been rerun.
Native MultiLineString, MultiPolygon and GeometryCollection remain unsupported; this
slice does not establish general geospatial parity.

The geography mismatch is narrowed to transcendental evaluation as a concrete
candidate. Trino 483's `greatCircleDistance` calls `java.lang.Math.sin` and
`Math.cos` in its [pinned source](https://github.com/trinodb/trino/blob/483/plugin/trino-geospatial/src/main/java/io/trino/plugin/geospatial/GeoFunctions.java#L1913-L1940).
On the exact row-30 latitude input, a live Trino 483 probe returned
`SIN(RADIANS(21.0056)) = 0.3584591945261834`; Kaveon's SQL endpoint returned
`0.35845919452618336`. This identifies a one-ULP trig difference but does not
prove it is the only cause of the distance delta. No change is retained: the
distance still differs by one ULP, and Trino's `Math` result depends on its
JDK/runtime implementation. A second probe held the rounded `atan2` operands
fixed at `0.9256961350201628` and `-0.3782679812100579`: Trino returned
`1.9587208617210337`, while Kaveon returned `1.9587208617210334`. The local
Trino 483 container reports Temurin OpenJDK `25.0.3+9`; this result is evidence
for that runtime, not a portable Java result. Keep the exact-result gate open
until the great-circle batch matches under the pinned Trino 483 runtime.
An isolated current-source Windows release replay of all 12 geography
precision fixture cases over three rounds produced 33 exact results and the
same row-30 mismatch in each round. It used source commit
`6ee33d637f2fe5c18d61aa50e22c7dd00f7f625d` and binary SHA-256
`6ad4e874ebf2dae86bb30e2fdf88990b88382430137dee491e2ffba1bb2da86c`. The
pre-existing local Docker Engine image rejected typed `DOUBLE` literals, so
it was not used for this receipt. See the [targeted replay receipt](evidence/trino-geography-precision-replay-2027-01-02.json).

The current-source 504M serial scan follow-up kept 32K Delta batches: 64K
batches, mmap, and two or four scan partitions per worker each regressed the
measured warm median on `sum_by_surface`. The exact output remained stable.
CPU timing attributed about 1.14–1.20 s per worker to Parquet `next_batch`
CPU and about 64 ms to local file-read CPU, directing the next scan work toward
decode CPU rather than more read-ahead or task fan-out. See the
[serial scan follow-up receipt](evidence/engine-504m-serial-scan-followup-2027-01-01.json).

A clean immutable dev image (commit `191cbab`) now confirms a distinct local
single-coordinator profile: on `surface_chat_sum`, read-only mmap improved
Kaveon's warm median from 2.66 s to 1.67 s (1.59x), with exact rows and schema.
Trino 483 measured 0.484 s and 0.463 s in the corresponding runs, so Kaveon
remains 3.60x slower with mmap. This does not overturn the prior distributed
`sum_by_surface` result: the SQL shape, node topology, and resource split differ.
Keep mmap opt-in; cold-cache, concurrency, distributed, and ADLS qualification
remain open. See the [clean-image mmap receipt](evidence/engine-504m-clean-image-mmap-surface-filter-2027-01-02.json).

The same clean Engine image now has a narrow distributed win on that filtered
SUM shape. With four Kaveon workers and one Trino node at 4 CPU/8 GiB each,
both returned the same exact one-row result. On an isolated matched Docker
volume, buffered Kaveon measured 189 ms warm and 219 ms after verified guest
page-cache eviction; Trino measured 430 ms and 462 ms. Mmap measured 173 ms
warm and 384 ms cold versus Trino at 459 ms and 499 ms. Host-bind repeats also
put mmap ahead of Trino, while buffered Kaveon was slower there, so storage and
cache conditions change the ranking. Mmap stays opt-in because it loses to the
buffered profile on the named-volume cold runs. This qualifies one local query,
not a multi-query, concurrency, ADLS, or deployment-wide win. See the
[distributed filtered-SUM receipt](evidence/engine-504m-distributed-surface-chat-filter-2027-01-02.json).

One separate local four-client run on the same snapshot mixed `surface_chat_sum`,
`one_day`, `sum_by_surface`, and `count_distinct_user_id`, with three measured
batches after serial warmups. Against one Trino 483 node at matched total 4 CPU
and 8 GiB, Kaveon returned all 12 exact results with no failures and measured
2.27x pooled exact-result QPS; pooled p95 was 7.89 s versus Trino's 19.35 s.
The single-query `surface_chat_sum` serial baseline in that run was still slower
on Kaveon (758 ms versus 480 ms), and host page cache was uncontrolled. This is
one mixed-load observation, not a general per-query, cold-cache, cloud, or
engine-wide win. See the [four-client concurrency receipt](evidence/engine-504m-mixed4-concurrency-2027-01-02.json).

The same filtered distributed SUM was also checked at per-worker local Delta
reader caps 2 and 4 against the earlier cap-1 named-volume run. All profiles
returned exact rows/schema and beat Trino in their paired warm and verified-cold
samples. Raising the cap did not improve the Kaveon medians: cap 1 was 189/219
ms warm/cold, cap 2 was 195/274 ms, and cap 4 was 226/268 ms. Because the cap
profiles used separate temporary volumes and run windows, this is not a
universal ranking. Keep cap 1 as the default; no tuning change is justified.
See the [reader-cap sweep receipt](evidence/engine-504m-distributed-reader-cap-sweep-2027-01-02.json).

A current pinned-image local comparison also passed exact full-table
`COUNT(DISTINCT user_id)` on the same 504M-row Delta snapshot. With equal
single-node 4 CPU/8 GiB budgets and one warmup plus three measured samples,
Kaveon's warm median was 6.78 s versus Trino 483 at 15.81 s (2.33x faster);
all samples returned the same one-column `BIGINT` result hash. This is a
shape-specific warm result only: host cache was uncontrolled, and it does not
qualify cold-cache, concurrent, or distributed performance. See the
[current distinct-count receipt](evidence/engine-504m-count-distinct-2027-01-02.json).

An opt-in `Utf8View` representation improved the serial `sum_by_surface`
median by about 22% over five warm samples, with exact result and schema.
However, two matched concurrency-4 runs of the same four-query mix measured
0.233 and 0.242 exact QPS with the view on versus 0.487 QPS with it off; all
12 requests per run remained exact and failure-free. Keep the representation
off by default. The serial result does not justify a cluster-wide change while
the concurrency cost is this large. See the
[UTF-8 view trade-off receipt](evidence/engine-504m-utf8view-tradeoff-2027-01-01.json).

Follow-up query-shape checks confirm that the effect is not general: with four
same-query clients, `sum_by_surface` reached 0.914 exact QPS with Utf8View on
versus 0.708 off, while `sum_by_country` fell to 0.193 on versus 0.607 off.
The on-only `sum_by_pair` run was exact 12/12 but reached 0.0948 pooled QPS
versus Trino's 0.1169, with p95 43.32 s versus 34.98 s. Its serial median was
10.67 s versus Trino's 8.39 s. No Utf8View-off pair control was run, so this
does not establish an on/off causal effect for that shape. Keep the global
default off; any future adaptive path needs cardinality-aware dispatch and its
own exactness and concurrency qualification. See the
[query-shape receipt](evidence/engine-504m-utf8view-query-shapes-2027-01-01.json).

The bounded two-text-key `SUM(BIGINT)` candidate was removed after a matched
504M test found no meaningful improvement over the pre-change image. Candidate
and baseline four-client Kaveon throughput were 0.08299 and 0.08266 exact QPS,
with p95 48.56 s and 48.77 s. Both were exact 12/12; Kaveon remained behind
Trino at 0.1125 QPS and 35.67 s p95. Serial medians were 11.79 s for the
candidate and 11.99 s for baseline, within uncontrolled cache/run-order
variation. The extra implementation complexity did not earn a measurable
benefit, so the general packed-key path remains in use. See the
[paired dictionary SUM receipt](evidence/engine-504m-paired-dictionary-sum-2027-01-01.json).

| Capability | State | Current contract | Acceptance evidence still required |
|---|---|---|---|
| Four-worker scale-out efficiency | Partial; measured wins on the fixed 504M corpus, with cold losses | Current image `sha256:9b8f6bb162c066565ac1d817d24469e7d3b07f67477dae5010a60fb5373bfbc9` vs Trino 483, same 504,000,000-row/126-file Delta manifest (`bf03a15c…`), four-worker local Docker profile: exact rows/schema on all 20 shapes. After one warmup and 3 measured repetitions, Kaveon won 20/20; median of per-query medians 970.6 vs 1,326.9 ms (0.732×). With 3 measured repetitions after per-file guest page-cache eviction verified to 0 resident fraction, Kaveon won 17/20; medians 1,208.7 vs 1,398.0 ms (0.865×), losing C04, F03, and `sum_by_surface`. Cgroup CPU-time median across per-query medians was 3.171 vs 5.338 core-seconds warm and 3.736 vs 5.624 after guest-cache eviction; Kaveon used less CPU on all 20 shapes in both runs. A separate four-client mixed F03/C04/`sum_by_surface`/`one_day` run was exact 24/24, throughput 1.388× and p95 ratio 0.721×, but host cache was shared/uncontrolled. Receipts: `tmp/goal-transaction-distributed-full20-buffer32k-current-20261207/` and `tmp/goal-transaction-distributed-full20-cold-current-20261207/`; summary in ignored `engine/audit/local-engine-evidence.md`. Scope is local and workload/profile-specific: guest eviction does not clear Docker Desktop host, filesystem, or device caches; this is not ADLS/AKS evidence or a broad engine win. Fresh January 1 current-dev rerun on the same 504M Delta manifest, with equal 8 CPU / 16 GiB budgets and the same temporary Linux Docker named volume, returned exact rows/schema on all five tested shapes and won all five warm medians: 0.85× surface, 0.69× country, 0.49× pair, 0.54× one-day, and 0.12× exact distinct latency. The default four-worker 4 CPU / 8 GiB named-volume profile lost `sum_by_surface` at 1.12×. A tuned two-worker profile (0.25 CPU coordinator, local parallelism two, two readers) was exact and won all five warm medians: 0.98× surface, 0.88× country, 0.57× pair, 0.37× one-day, and 0.10× exact distinct. On a Windows bind mount the default profile was 2.04× slower, and raising its reader cap to four regressed to 2.35×. This is warm-only and profile-dependent, not cloud or engine-wide qualification. A repeated tuned 4 CPU / 8 GiB `sum_by_surface` screen measured a 1.503 s Kaveon serial median vs 1.423 s Trino and four-client throughput 0.678 vs 0.703 QPS (p95 5.926 vs 5.884 s); all 12 requests per engine were exact, but Kaveon trailed. The five serial wins are run-specific, and one query is not broad mixed-load qualification. On January 2, the opt-in adaptive 8 KiB narrow-projection path returned exact rows/schema for `sum_by_surface`, `sum_by_country`, and `sum_by_pair` against Trino 483 on the same Delta snapshot. Adaptive Kaveon remained slower than Trino on `sum_by_surface` (1.413 s warm, 1.587 s guest-cold vs 1.360 s and 1.418 s); it won the measured medians for `sum_by_country` and `sum_by_pair`. Matched fixed-32 KiB Kaveon runs showed mixed buffer effects: country improved warm but regressed guest-cold, while pair regressed warm but improved guest-cold. No consistent buffer win is established, and the opt-in path does not close the remaining workload or cold-performance gaps. Receipt: `docs/engineering/evidence/engine-504m-adaptive-projection-buffer-2027-01-02.json`. Receipts: `docs/engineering/evidence/engine-504m-local-receipts-2027-01-01.json` and `docs/engineering/evidence/engine-504m-local-mixed-load-2027-01-01.json`. | Address the three cache-evicted losses and repeat under randomized host-load blocks; expand query shapes/concurrency and qualify remote object storage and deployed resource cost before broad claims. |
| Final-merge repartition materialization | Implemented (bounded) | Recursive high-cardinality aggregate repartition now streams the two binary grouped-state columns directly into per-partition Arrow builders instead of materializing row-index `take` batches. It preserves null state values, partition hashing, spill cleanup, and the existing depth cap. Broadcast final merges divide prepaid input-batch admission across selected sibling workers, so tight shared budgets reach the spill path instead of failing during per-worker prepayment. Exact skew/replay and release pressure evidence are recorded in `docs/qualification/track1-final-merge-repartition-streaming-2026-11-03.md`. | Measure allocation/CPU reduction on representative high-cardinality workloads and qualify the deployed image; this does not close the broader adaptive aggregate-exchange boundary. |
| Corpus update note | Evidence | The authoritative T-SQL corpus is now 201 cases; the historical long-form capability row below still contains older evidence pointers and is superseded by the current corpus/header above. | Keep the corpus count, implementation pin, and qualification links synchronized. |
| Worker discovery and scheduling | Qualified (bounded) | Coordinator assigns fragments and retries tasks across compatible workers; task dispatch now carries the coordinator's concrete file/row-group split assignment into the worker fragment, so a worker consumes pinned splits instead of re-enumerating a changed local table. Fragments without that optional metadata retain the local fallback for rolling compatibility. The declared three-worker Docker/AKS topology has exact skew, forced-loss, repeated-pressure, and graceful node-drain evidence. A current release-binary two-worker smoke rerun passed all six distributed cases (paging, scan, filtered count, grouped count, join count, and TopN) with exact rows and distributed stages (`docs/qualification/distributed-smoke-release-2026-10-20.md`). Focused local evidence: `docs/qualification/track1-task-split-consumption-2026-10-18.md`. | Additional supported topologies and endurance qualification; remote object-store split assignment remains a separate cloud qualification. |
| Hash exchange and repartition | Qualified (bounded) | Authenticated Arrow exchange, stable partitioning (including nested array, map, and row keys), bounded payloads, replayable spools, fail-closed live quota rejection, cleanup, and direct in-memory store insertions applying the same chunk bounds as wire decoding (`docs/qualification/track1-exchange-store-insertion-bounds-2026-10-18.md`), 900-second ADLS soak, and a qualified AKS object-store fault/retry run with zero retained files (`docs/qualification/track1-aks-storage-fault-current-2026-10-16.md`). Nested map/row keys use a canonical fallback because Arrow RowConverter does not support Map values. Coordinator disk exchange chunks are now synced before indexing, with local restart/reclaim and failed-write cleanup evidence in `docs/qualification/track1-disk-exchange-durable-chunks-2026-10-18.md`. In-memory coordinator assembly reserves one exact payload buffer after chunk validation, avoiding repeated growth copies (`docs/qualification/track1-exchange-assembly-buffer-2026-10-18.md`). Streaming producers start at one configured chunk capacity, avoiding first-chunk growth churn (`docs/qualification/track1-streaming-exchange-buffer-2026-10-18.md`). | Longer mixed-workload endurance, broader topologies, and cross-region/object-store qualification. |
| Distributed joins | Partial | Coordinator cancellation now fans out cancellation requests concurrently to all active workers so one slow worker cannot delay cleanup on the others (`docs/qualification/track1-cancellation-worker-fanout-2026-10-18.md`). Join build costing now ceilings positive filtered row/byte estimates to avoid zero-cardinality broadcast choices (`track1-join-cost-upper-bound-2026-10-18.md`). DISTINCT subqueries now retain conservative source bounds for safe small-build broadcast costing, with exact optimizer evidence in `track1-join-distinct-bound-2026-10-18.md`. Partitioned and broadcast hash joins (including safe right-side broadcast for left outer joins), residuals, outer joins, semi/anti joins, measured local join spill, and spilled partitioned inner joins retain non-equi residual semantics with exact local evidence in `track1-join-residual-spill-2026-10-18.md`). Empty filtered build partitions now emit typed zero-row batches, preserving LEFT JOIN NULL extension and output schema in local/three-worker execution (`docs/qualification/track1-join-empty-build-null-extension-2026-10-18.md`). Fail-closed spill-device quota handling with cleanup coverage, bounded AKS outer-join/skew evidence (`docs/qualification/track1-aks-join-gates-current-2026-10-16.md`), a clean-baseline AKS fault/pressure rerun with forced worker-loss retry and exact recovery, and an exact-repeat bounded high-cardinality self-join over the 504M-row table (`docs/qualification/track1-aks-high-cardinality-join-2026-10-15.md`). UInt32 equality keys now widen losslessly through the hash representation (`docs/qualification/track1-join-uint32-key-2026-10-18.md`). Float32/REAL join keys now retain exact typed identity through build-side runtime filtering, including the precision-boundary differential in `docs/qualification/track1-runtime-filter-float32-2026-10-18.md`. Decimal128 single-key joins now use a typed i128 runtime-filter index and exact storage IN literals, with local and partitioned evidence in `docs/qualification/track1-runtime-filter-decimal128-join-index-2026-10-18.md`. Date64 single-key joins now use a typed i64 runtime-filter index and exact storage literals, with local and partitioned evidence in `docs/qualification/track1-runtime-filter-date64-join-index-2026-10-18.md`. | AKS disk-exhaustion, larger high-cardinality joins, sustained mixed-workload qualification, and broader adaptive filter exchange/cloud qualification. |
| Distributed aggregates | Partial | Grouped exact COUNT(DISTINCT) state exchange now has an in-process three-worker-style regression covering duplicate values across worker states, NULL exclusion, and an empty partition, with bounded local admission evidence (`docs/qualification/track1-count-distinct-state-exchange-2026-10-18.md`). Distinct-state merges now validate both incoming sets and reject malformed NULL-bearing state before union, preserving duplicate/empty neutrality (`docs/qualification/track1-distinct-state-null-merge-invariant-2026-10-18.md`). The API JSON scalar merge shortcut remains fail-closed for exact grouped COUNT(DISTINCT) because it cannot carry or union typed distinct state (`docs/qualification/track1-count-distinct-api-merge-boundary-2026-10-18.md`). Exact DISTINCT aggregate plans also bypass the scalar JSON merge contract, preserving typed fragment-state semantics (`docs/qualification/track1-distinct-state-api-routing-2026-10-18.md`). Typed compact distinct-state decoding now rejects unknown tags and oversized declared payloads before allocation, failing closed (`docs/qualification/track1-distinct-state-malformed-payload-2026-10-18.md`). Coordinator extrema merge now compares mixed signed and unsigned integers exactly, including values beyond f64 precision (`docs/qualification/track1-aggregate-mixed-integer-extrema-2026-10-18.md`). Coordinator extrema merge compares same-type signed and unsigned integer values exactly before floating-point fallback, preserving adjacent UInt64 values near u64::MAX (`docs/qualification/track1-aggregate-uint64-extrema-2026-10-18.md`). Coordinator partial-aggregate merge now preserves Boolean MIN/MAX ordering (`false < true`) with exact regression evidence in `docs/qualification/track1-aggregate-boolean-min-max-2026-10-18.md`.  Typed aggregate exchange now checks u64 count accumulation and fails closed before mutating partial state on overflow (`docs/qualification/track1-aggregate-count-overflow-2026-10-18.md`). Partial/final aggregation, exact distinct, AVG, grouped spill, adaptive partials with bounded coalescing reservations (`docs/qualification/track1-adaptive-partial-coalesce-memory-2026-10-18.md`), retained pass-through batches charged during coalescing (`docs/qualification/track1-aggregate-coalesced-memory-2026-10-18.md`), hybrid final merge, and exact distinct states backed by `ahash::AHashSet` with deterministic sorted serialization for exchange/compact-state merges. Partitioned final merges now enable the columnar selected-row path by default, avoiding intermediate Arrow filter/take allocations while retaining a per-layout fallback (evidence: `track1-aggregate-zero-copy-selected-rows-2026-10-18.md`). The columnar final-merge boundary also rejects malformed exchange row counts before indexing binary state columns, failing closed instead of panicking; bounded final-merge skew repartition now records the number of repartitioned buckets and deepest level, and fails closed at the configured level cap. Partitioned aggregate operators cache their immutable exchanged group-key and aggregate-state output types across streaming partial rounds and spill retries, with exact executor evidence in `docs/qualification/track1-aggregate-output-type-cache-2026-10-18.md`. Columnar index-growth admission now saturates incoming-row arithmetic and compares large-table thresholds without overflow, with a focused guard in `docs/qualification/track1-aggregate-growth-admission-2026-10-18.md`. Single `Int64` group-key `COUNT(*)` batches now use a fused hash/slot/count path that avoids packed-row scratch arrays, with exact local evidence in `docs/qualification/track1-aggregate-int64-count-fast-path-2026-10-18.md`. Single `Int64` group-key `SUM(Int64)` batches now use the corresponding fused path while preserving null-value semantics, with exact local evidence in `docs/qualification/track1-aggregate-int64-sum-fast-path-2026-10-18.md`. The combined single-key `COUNT(*)` plus `SUM(Int64)` shape now resolves one slot and updates both states in one pass, with exact local evidence in `docs/qualification/track1-aggregate-int64-count-sum-fast-path-2026-10-18.md`. Shared-pressure final-merge spilling is qualified on the local bounded-memory topology, including grouped spill, source refusal, TopN-tail cleanup, and null-distinct behavior (`docs/qualification/track1-final-merge-shared-pressure-2026-10-18.md`). Exact grouped distinct replay now also unions duplicate values split across multiple spill runs and releases all spill/memory reservations (`docs/qualification/track1-count-distinct-spill-replay-2026-10-18.md`). Multiple exact `COUNT(DISTINCT ...)` aggregates in one grouped plan now have local, layout, and three-worker differential evidence (`docs/qualification/track1-count-distinct-multiple-grouped-2026-10-19.md`). The coordinator partial-aggregate merge now uses hash lookup with one final deterministic key sort, reducing high-cardinality merge overhead while preserving exact rows (`docs/qualification/track1-aggregate-merge-hash-map-2026-10-18.md`). Dictionary-encoded UTF-8 group keys now defer Arc string materialization for unreferenced dictionary entries while preserving logical nulls and codes, with exact local and three-worker evidence (`docs/qualification/track1-aggregate-dictionary-materialization-2026-10-18.md`). The partitioned final merge selected-row path no longer double-charges the full queued input batch; a 20,000-row wide batch with one selected row succeeds under a 64 KiB merge budget with exact one-group output and zero retained memory (`docs/qualification/track1-aggregate-selected-merge-input-accounting-2026-10-18.md`). A current-image five-run full-table grouped aggregate has exact repeated results across all three workers (observed p95 26.453s), and a ten-round mixed workload has 40/40 exact results with zero failures or restarts. Evidence: `track1-aks-scale-aggregate-5x-current-2026-10-16.md`, `track1-aks-mixed-workload-10round-2026-10-16.md`, `track1-exact-distinct-state-2026-10-18.md`, `track1-aggregate-exchange-bounds-2026-10-18.md`, and `track1-count-distinct-nested-values-2026-10-18.md`. | Larger-scale skew policy, physical disk exhaustion, broader topologies, and a universal latency SLO; cloud and deployed endurance qualification remain open. |
| Windows | Partial | Distributed row-number and compatible partitioned windows are qualified; the current image passes an exact-repeat partitioned `ROW_NUMBER()` plus `QUALIFY` gate across three workers. Windows whose partition keys are the same set in a different order now share one canonical hash exchange. Empty root partitions now emit typed empty batches that preserve projected/window output schema and zero-row semantics (`docs/qualification/track1-window-empty-partitions-schema-2026-10-18.md`). Expressions with those shared keys but independent orderings retain one exchange while evaluating each frame separately; planner evidence is in `track1-window-shared-partition-different-order-2026-10-18.md`. Within one window operator, identical partition/order layouts now reuse one reference-counted lexsort permutation across expressions, avoiding repeated index-buffer copies while preserving independent frame evaluation; executor evidence is in `docs/qualification/track1-window-sort-reuse-2026-10-18.md`. Independent window expressions now evaluate concurrently over the shared immutable batch and permutation, with deterministic declaration-order output; evidence is in `docs/qualification/track1-window-expression-parallelism-2026-10-18.md`. The in-process three-worker differential now compares this shape across Parquet layouts, with evidence in `track1-window-shared-partition-different-order-differential-2026-10-18.md`. Partitioned execution also reuses normalized Arrow peer comparators while grouping each batch, with local evidence in `docs/qualification/track1-window-peer-comparator-reuse-2026-10-18.md`. The differential corpus also checks deterministic unpartitioned ordering and value-window `IGNORE NULLS` semantics for `NTH_VALUE`, `FIRST_VALUE`, `LAST_VALUE`, `LAG`, and `LEAD`, including offset/default handling. A bounded partitioned `FIRST_VALUE`/`LAST_VALUE`/`NTH_VALUE` differential now covers nullable values, `IGNORE NULLS`, explicit `ROWS` frames, deterministic ties, and exact local versus three-worker results (`docs/qualification/track2-window-value-functions-distributed-2026-10-18.md`). A focused three-worker differential now verifies partitioned `DENSE_RANK()` peer ties against local execution (`docs/qualification/track1-window-dense-rank-ties-2026-10-18.md`). A bounded partitioned `NTILE(3)`/`NTILE(5)` differential now verifies larger-bucket-first assignment with repeated nullable ordering values and `NULLS FIRST` against local execution (`docs/qualification/track1-window-ntile-ties-nulls-2026-10-18.md`). A partitioned `PERCENT_RANK()`/`CUME_DIST()` differential now verifies peer-aware rank and cumulative boundaries with the same nullable ordering against local execution (`docs/qualification/track1-window-percent-rank-cume-dist-2026-10-18.md`). Separate three-worker differentials verify the current centralized unpartitioned `ROW_NUMBER()` global order and unpartitioned `RANK()`/`DENSE_RANK()` peer ties (`docs/qualification/track1-window-unpartitioned-global-order-2026-10-18.md`, `docs/qualification/track1-window-unpartitioned-rank-ties-2026-10-18.md`). `RANGE` frames with numeric offsets now accept `Float32` ordering with explicit NaN/null handling and `UInt32` ordering with exact widened boundary arithmetic, matching the existing numeric frame contract (`docs/qualification/track1-window-range-uint32-2026-10-18.md`). `TINYINT` ordering now uses the exact widened integer boundary path, with partitioned local/three-worker exact-count evidence across both directions, NULL orders, and preceding/following bounds (`docs/qualification/track1-window-tinyint-range-distributed-2026-10-18.md`). Fixed-duration `INTERVAL '<n>' SECOND` bounds now work over `TIMESTAMP` ordering with physical-unit conversion and local/three-worker exact differential evidence (`docs/qualification/track2-window-timestamp-range-interval-2026-10-18.md`). Calendar `INTERVAL '<n>' MONTH`/`YEAR` bounds over `DATE` now use end-of-month clamping with exact local/three-worker evidence. Signed narrow-input window `SUM` now widens exact `TINYINT`/`SMALLINT` values through an `i128` accumulator to `BIGINT`, accepts `REAL` through the existing `Float64` path, and matches local with a three-worker partitioned differential (`docs/qualification/track1-window-narrow-sum-distributed-2026-10-18.md`). Mixed-key and unpartitioned execution remain centralized for correctness. Mixed `PARTITION BY` keys now have an exact planner guard proving the final single-task stage, with evidence in `track1-window-mixed-partition-2026-10-18.md`. NULL partition keys are retained as one partition for ordered windows, with local execution evidence in `track1-window-null-partition-2026-10-18.md`. A new fail-closed guard keeps windows with distinct relation-qualified keys that collapse to the same leaf name on the centralized path rather than silently hashing only one key (`docs/qualification/track1-window-qualified-key-guard-2026-10-18.md`). | Parallel execution for the remaining window shapes and broader distributed-window corpus; the global sort/exchange remains centralized and qualified exchange-key identity is still required before that path can be distributed. |
| Global ORDER BY and TopN | Partial | Positive-limit queries whose workers are all filtered empty now retain the worker schema and return zero rows rather than failing the coordinator completion (`docs/qualification/track1-global-topn-empty-worker-result-2026-10-18.md`). Inputs distribute and a coordinator merge preserves exact global ordering; ordinal keys that survive wildcard expansion are rebound to the final output scope, generic `ORDER BY … LIMIT` is applied only after the global merge, `FETCH FIRST/NEXT … WITH TIES` preserves the boundary peer set, and already-sorted worker candidates use a bounded k-way merge fast path for integer, non-integer, and multi-key orderings without concatenating payload columns. Common narrow and wide signed/unsigned integer keys now use the typed selection/merge path with the same Arrow null and direction semantics (`docs/qualification/track1-global-topn-narrow-integer-2026-10-18.md`). A three-worker `UInt64` merge also preserves `u64::MAX`, adjacent extrema, and `NULLS LAST` against a single-partition lexsort reference (`docs/qualification/track1-global-topn-uint64-extrema-2026-10-18.md`). Single-key Decimal256 candidates now use exact Arrow `i256` ranking without narrowing; an in-process three-worker candidate merge matches the single-partition lexsort reference, with evidence in `docs/qualification/track1-global-topn-decimal256-2026-10-18.md`. Finite non-null Float32 keys now use a typed selection comparator while NaN and NULL retain Arrow fallback semantics, with exact evidence in `docs/qualification/track1-global-topn-float32-2026-10-18.md`. Finite non-null Float64 keys now use the same typed comparator, with NaN and NULL retaining Arrow fallback semantics, with exact evidence in `docs/qualification/track1-global-topn-float64-2026-10-18.md`. A focused differential now compares the complete `FETCH FIRST 1 ROW WITH TIES` boundary peer set across a three-worker merge, with a repeated-run determinism check (`docs/qualification/track1-global-topn-fetch-with-ties-differential-2026-10-18.md`). The current image passes an exact-repeat multi-column `NULLS LAST` + `OFFSET`/`LIMIT` gate across three workers. Zero-limit ordered queries bypass the distributed TopN dispatcher, avoiding worker work and the empty-candidate failure path (`docs/qualification/track1-global-topn-zero-limit-2026-10-18.md`). Positive-limit merges now retain a typed empty candidate when every worker partition is filtered empty, preserving the schema and zero-row result instead of failing (`docs/qualification/track1-global-topn-empty-partitions-2026-10-18.md`). The coordinator now folds completed worker candidates incrementally, retaining one bounded global candidate instead of every worker batch; exact local evidence is recorded in `track1-global-topn-incremental-merge-2026-10-18.md`. Multi-key integer candidates use a bounded heap merge with exact differential coverage in `docs/qualification/track1-global-topn-multi-integer-heap-2026-10-18.md`. Sorted candidate merges now compare source-batch keys without concatenating coordinator-wide key arrays, with exact executor evidence in `docs/qualification/track1-global-topn-source-key-merge-2026-10-18.md`. Empty worker candidates are filtered before typed key evaluation and sorted comparator construction, with exact evidence in `docs/qualification/track1-global-topn-empty-candidates-2026-10-18.md`. The current HTTP contract still materializes the bounded JSON result before inline response or page spooling; the exact boundary and required protocol work are recorded in `docs/qualification/track1-global-topn-ordered-response-boundary-2026-10-18.md`. | Fully parallel ordered result stream without a coordinator bottleneck; requires an ordered Arrow stream/frontier protocol and failure/cache semantics. |
| Memory admission and spill | Qualified (bounded) | Per-query reservations, resource groups, bounded spill, cancellation cleanup, fail-closed limits, and current-image AKS evidence: 1,386/1,386 exact requests over 900 seconds with zero retained exchange/spill files and no unexpected restarts, ten concurrent mixed-workload rounds with zero retained worker spill, and a current four-client 120-second soak with 168/168 exact requests, zero failures or unexpected restarts, and unchanged retained-file counts (`track1-aks-soak-current-2026-10-16.md`). Speculative aggregate prefixes now release their reservations before replaying into partitioned spill, with a focused unread-tail and memory-accounting regression (`docs/qualification/track1-prefix-replay-memory-2026-10-18.md`). Streaming spill readers retain their run ownership until EOF, so an owner drop cannot remove an active file or release its byte reservation early; exact local evidence is in `docs/qualification/track1-spill-reader-lifetime-2026-10-18.md`. Spill writers fail closed on a publication rename conflict, remove their unpublished partial artifact, and release all reservations (`docs/qualification/track1-spill-publication-failure-2026-10-18.md`). Mid-stream spill quota exhaustion now removes the unfinished partial artifact and releases reservations with no residual files (`docs/qualification/track1-spill-mid-stream-exhaustion-2026-10-18.md`). Spill writers publish completed Arrow streams through an atomic partial-to-final rename, sync the complete stream before publication, and sync the containing directory on Unix so both bytes and the final directory entry are durable (`docs/qualification/track1-spill-atomic-publication-2026-10-18.md`, `docs/qualification/track1-spill-durable-publication-2026-10-18.md`, `docs/qualification/track1-spill-directory-durability-2026-10-18.md`). Evidence: `track1-aks-current-soak-900-c3-2026-10-16.md` and `track1-aks-mixed-workload-10round-2026-10-16.md`. | Physical disk exhaustion, process restart cleanup, node loss during a soak, longer endurance, broader topologies, and cloud spill behavior beyond the declared image/topology. |
| Cancellation and retry | Qualified (bounded) | Client cancellation and retry propagate through stages and exchange cleanup. A three-stage runtime regression verifies that cancellation queues each exchange cleanup exactly once and repeated cancellation does not duplicate cleanup. Worker finalization now also removes all in-memory exchange chunks for the query under one store lock and rejects late uploads with a bounded terminal-marker fence; when the finished-query map is full, it evicts the oldest expiry so the newest cancellation cannot be recreated by a late upload (`track1-multistage-cancellation-cleanup-2026-10-18.md`, `track1-finished-query-fence-bounds-2026-10-18.md`). Coordinator exchange deletion retries only transient transport/5xx failures with three bounded attempts, while terminal 404/auth errors are not retried (`docs/qualification/track1-exchange-release-retry-2026-10-18.md`). Remote exchange uploads now apply the same bounded per-chunk retry policy to transport/5xx worker failures while leaving terminal 4xx responses immediate (`docs/qualification/track1-exchange-upload-retry-2026-10-18.md`). | Long-running federated cancellation under pressure and injected deployed worker-loss cleanup. |
| Worker-loss recovery | Qualified (bounded) | Replacement-worker recovery preserves exact results and snapshot pinning for the declared three-worker gate. The local control-plane gate now also removes two workers sequentially, rebuilds the affected exchange twice on the final survivor, and finishes within the configured retry budget (`docs/qualification/track1-local-sequential-worker-loss-2026-10-18.md`). A completion from a superseded worker attempt is rejected before replay, preserving current-attempt fencing and exchange cleanup ownership (`docs/qualification/track1-worker-loss-stale-attempt-2026-10-18.md`). Stage telemetry is idempotent across retry attempts: one current row per partition, with complete retry history retained in the recovery record (`docs/qualification/track1-worker-loss-telemetry-idempotence-2026-10-18.md`). The current source-level reliability subset passes all nine selected worker-loss, distributed spill, cancellation, and restart tests (`docs/qualification/distributed-reliability-subset-2026-10-20.md`). | AKS node-drain and repeated-loss endurance under pressure. |
| Coordinator restart | Qualified (bounded) | Idle and active-query cleanup are fail-closed; an in-flight query is interrupted safely, workers reregister, and the exact post-restart probe passes on the declared topology (`docs/qualification/track1-aks-coordinator-loss-current-2026-10-16.md`). The local journal restart and concurrent replacement-coordinator append gates also pass, preserving parseable terminal history and explicit recovered-record state (`docs/qualification/track1-coordinator-journal-takeover-2026-10-18.md`). | Multi-coordinator/failover survival with in-flight query continuity. |
| Snapshot consistency | Implemented | Fragments pin catalog and Delta versions for a statement and its retries. Replacement-worker selection rejects a worker that drifts to a newer catalog snapshot during recovery and removes heartbeat-lapsed workers before capacity evaluation, with coordinator evidence in `docs/qualification/track1-snapshot-drift-recovery-2026-10-18.md`. Terminal query-journal records are flushed and synced before append completion, with local reopen/concurrency evidence in `docs/qualification/track1-query-journal-durable-append-2026-10-18.md`. Bounded journal compaction now syncs the replacement file before the atomic publish rename, preserving the same interprocess coordinator fencing (`docs/qualification/track1-coordinator-journal-compaction-durability-2026-10-18.md`). A surviving coordinator now reopens the current journal inode after peer compaction before appending, so takeover records remain visible after restart (`docs/qualification/track1-coordinator-journal-failover-fence-2026-10-18.md`). | Cross-coordinator recovery qualification, journal replication, and live heartbeat drift during failover. |
| Result-cache identity | Implemented (bounded) | Completed results are keyed by normalized SQL, including SQL comments treated as lexical whitespace, catalog/schema snapshot, authorization scope, bound-parameter digest, pinned Delta versions, and time zone. Quoted literals and identifiers remain byte-sensitive, so comment-like text cannot alias another statement. Periodic coordinator housekeeping now removes cold expired entries and releases their byte budget; focused regressions are retained in `docs/qualification/track1-result-cache-comment-normalization-2026-10-18.md` and `docs/qualification/track1-result-cache-housekeeping-2026-10-18.md`. Cache admission and committed byte accounting now saturate at the `u64` boundary and evict before wraparound, with focused evidence in `docs/qualification/track1-result-cache-byte-accounting-2026-10-18.md`. Source identity changes now miss only the affected result while preserving unrelated entries, with focused behavioral evidence in `docs/qualification/track1-result-cache-source-invalidation-2026-10-18.md`. Docker full-topology qualification records 10/10 warm hits with p50 11.983 ms, p95/max 15.336 ms, and a coordinator-restart miss that repopulates the cache (`docs/qualification/cache-slo-docker-2026-10-20.md`). | Broader external-client qualification and deployed cloud-image latency/invalidation evidence. |
| Runtime dynamic filtering | Partial | Build-side filters reduce probe work before hashing; eligible single-key and composite-key (independent safe `IN` projections) Delta scans, Iceberg manifest scans, local Parquet file/directory scans, ADLS single-object readers, and object-directory scans accept build-side predicates before decoding; the operator interface applies every safe conjunction child before falling back and folds same-column `OR`-of-`IN` predicates into one exact filter. Composite predicates now reach the composite storage branch, NULL build keys are excluded from the safe projections, and partitioned execution has an exact-result composite-key regression. Composite probe batches now apply cached per-component supersets before the exact tuple lookup, rejecting impossible components without changing cross-product or NULL semantics; exact local evidence is in `docs/qualification/track1-runtime-filter-composite-components-2026-10-18.md`. Directory partition values are folded first, so matching files are pruned and physical-column residuals reach the decoder. Object Delta sources retain pinned add-action statistics, and Iceberg sources retain manifest facts, so a late filter can prune remaining files before they open. ADLS single-object readers defer lane/decoder startup until the first batch, allowing a late predicate to reach row-group and lane construction. Date32 and Date64 runtime-filter values are accepted by Parquet statistics/bloom-filter matching and the row-level residual predicate compiler; timestamp keys now use the same safe path, with local Parquet and partitioned-join regressions recorded in `track1-runtime-filter-timestamp-2026-10-18.md`. Time32/Time64 keys now use the exact integer-to-column path, with local Time64 Parquet evidence in `track1-runtime-filter-time64-2026-10-18.md`. Single-key TIME32/TIME64 joins now build native unit-checked runtime-filter indexes instead of composite row keys, with exact local and three-worker evidence in `docs/qualification/track1-runtime-filter-time-native-2026-10-18.md`. Decimal128 equality runtime filters now retag wider build precision to the probe precision without changing the exact unscaled value; the local Parquet evidence is recorded in `track1-runtime-filter-decimal-2026-10-18.md`. Fixed-length Decimal128 Parquet statistics now decode exact signed bounds for row-group pruning, with local storage and partitioned-join evidence in `docs/qualification/track1-runtime-filter-decimal128-fixed-stats-2026-10-18.md`. Decimal256 equality runtime filters now cross the predicate ABI as exact decimal text and are reconstructed as typed 256-bit Arrow literals without narrowing; local Parquet and executor evidence is recorded in `track1-runtime-filter-decimal256-2026-10-18.md`. Float32 equality runtime filters now narrow only exactly representable build values to the probe type; local Parquet evidence is recorded in `track1-runtime-filter-float32-2026-10-18.md`. Float64 equality runtime filters now retain exact Parquet DOUBLE values before row-group filtering, with local evidence in `track1-runtime-filter-float64-2026-10-18.md`. The generic object-store reader also preserves Float64 values with late materialisation before decode; evidence is in `track1-object-float64-runtime-filter-2026-10-18.md`. Non-finite Float32/Float64 build literals now fail closed before source pushdown, preserving exact executor semantics; local evidence is recorded in `track1-runtime-filter-non-finite-floats-2026-10-18.md`. Narrow signed/unsigned integer and Date32/Time32 runtime literals now validate the target range before pushdown, so overflow and negative-to-unsigned values fail closed instead of wrapping; local regression evidence is recorded in `track1-runtime-filter-narrow-integer-range-2026-10-18.md`. Dictionary columns now unwrap to their value type when constructing runtime-filter literals, extending exact pushdown to numeric, boolean, temporal, and decimal dictionary values (`docs/qualification/track1-runtime-filter-dictionary-values-2026-10-18.md`). Single-key boolean joins now use a typed hash index and exact boolean storage `IN` predicates, with local executor evidence in `docs/qualification/track1-runtime-filter-boolean-index-2026-10-18.md`. Empty inner/semi build partitions now short-circuit the probe operator before opening or decoding probe batches, preserving exact empty results without a scan. The local/three-worker empty-build qualification is recorded in `docs/qualification/track1-runtime-filter-empty-build-distributed-2026-10-18.md`. Single-key storage `IN` predicates now emit each distinct build value once, avoiding redundant pushdown literals while preserving duplicate join output semantics (`docs/qualification/track1-runtime-filter-storage-dedupe-2026-10-18.md`). Query scan telemetry exposes accepted runtime-filter count and value count, with focused object-Delta, Iceberg, and ADLS regressions; the local ADLS evidence is retained in `track1-adls-runtime-filter-local-2026-10-15.md`. The deployed image passes an exact-repeat three-worker Delta join probe with three accepted filters carrying four values per run; the evidence is in `track1-aks-runtime-filter-join-current-2026-10-16.md`. The Date64 local-Parquet focused qualification is recorded in `track1-date64-runtime-filter-2026-10-17.md`. Decimal128 and Decimal256 storage literals now use checked exact scale conversion, including the public Parquet reader validation path; local evidence is recorded in `docs/qualification/track1-runtime-filter-decimal-scale-conversion-2026-10-18.md`. The underlying page-index/Bloom and late-materialisation storage gate is qualified across local, ADLS-shaped, and generic object readers in `track1-page-index-bloom-storage-2026-10-18.md`. | Qualify measurable file/row-group pruning on representative cloud datasets; repeat timestamp behavior on the deployed image, then cover remaining type/exchange edges and cloud snapshot qualification. |
| Join reordering and skew mitigation | Partial | Statistics-aware planning can reorder eligible inner equi-joins, preserve the original output order through an explicit projection, and choose a bounded broadcast build. Exact row-count/schema/byte estimates are available for Parquet, Delta, and local Iceberg snapshots; the Iceberg regression also guards the byte hint used by the broadcast cap. When both sides expose byte estimates, inner-join build selection now prefers the narrower serialized relation before falling back to rows, with exact evidence in `docs/qualification/track1-join-byte-cost-2026-10-18.md`. Derived relations now retain a safe cardinality bound through an outer filter when the bounded subquery is below it, so `LIMIT`-bounded build inputs still qualify for broadcast (`docs/qualification/track1-derived-filter-join-bound-2026-10-18.md`). Limit/offset byte estimates now use a ceiling upper bound, preserving a non-zero build footprint for small non-empty derived relations (`docs/qualification/track1-join-limit-byte-bound-2026-10-18.md`). The differential corpus passes four-way and five-way repeated-dimension joins with exact local/partitioned results (`docs/qualification/track1-join-four-way-reorder-2026-10-18.md`). Join spill telemetry records non-empty partition counts, total rows, min/max rows, and a bounded max-to-mean skew ratio at each spill level from run-write facts. A bounded secondary split now routes a measured multi-key hot bucket through the next salt when it has at least 4,096 rows and is at least four times the exact non-empty mean; row and encoded-byte skew independently select the corresponding largest bucket, including when the byte-largest bucket is not the row-largest (`docs/qualification/track1-join-skew-byte-index-2026-10-18.md`). Single-hot-key buckets remain on the depth-capped fail-closed path (`docs/qualification/track1-join-skew-telemetry-2026-10-18.md`). The same bounded policy recognizes encoded-byte skew with an independent 4 MiB floor, with exact local evidence in `docs/qualification/track1-join-skew-byte-policy-2026-10-18.md`). Local exact-ratio, hash-alignment, and cleanup gates are also recorded in `docs/qualification/track1-join-skew-local-2026-10-18.md`). A bounded cost-based rewrite now enumerates connected left-deep orders for three- through eight-relation inner equi-join chains using exact row/byte source facts, orients generated keys for physical inputs, and restores original output order with an explicit projection (`docs/qualification/track1-three-way-join-reordering-2026-10-18.md`, `docs/qualification/track1-four-way-join-reordering-2026-10-19.md`, `docs/qualification/track1-seven-eight-way-join-reordering-2026-10-19.md`). Nine-plus relation, bushy-plan, and selectivity-aware enumeration remains out of scope. | AKS qualification of the skew policy under high-cardinality/skewed joins; broader nine-plus relation/bushy cost model and additional plan-regression corpus. |
| Connector federation | Partial | A focused server differential joins tables from two independent native catalog roots and checks exact local-versus-three-worker rows, output schema, and reservation cleanup (`independent_catalog_roots_join_exactly_locally_and_across_workers`). The two-worker local Docker gate also compared five query shapes across two native local-backed catalogs against Trino 483, including Parquet/Parquet and Parquet/Delta variants; all five cases in each variant matched ordered results and schemas, and tasks ran on both workers. These results qualify native local-storage federation only. Registered SQL sources remain single-source API passthroughs; SQL-source-to-lake and cross-SQL-source joins, pushdown boundaries, cross-source snapshot/error semantics, cancellation, resource accounting, and live external federation remain unimplemented or unqualified. | Implement and qualify authenticated SQL-source-to-lake execution and pushdown; define cross-source consistency/error semantics, cancellation and resource accounting; qualify live external federation. |
| Fabric Warehouse transactional workflow | Harness-only; live qualification pending | The fail-closed runner requires an explicitly disposable Warehouse and isolated Kaveon target, verifies the endpoint/database, uses a run-scoped schema, sanitizes errors, and requires cleanup. The local probe exercises rollback/visibility, two-record commit visibility, and revision-guarded concurrent writers (one conditional update wins; the other gets a zero-row conflict or serialization SQLSTATE 40001). Local tests validate the harness only; no live Fabric receipt exists and Kaveon's product-record endpoint is not general Fabric-style user-table DML. | Run paired probes against explicitly disposable targets; archive sanitized receipts; qualify statement-failure semantics, restart recovery, transaction performance, and capacity cost separately. |
| Trino Python client result contract | Qualified locally on a pinned clean image (106 cases) | Stock Trino Python DB-API client 0.339.0 against Trino 483 passed all 106 fixture-declared exact decoded-result, complete-column-signature, and error-contract checks. The endpoint used the clean Engine image digest `sha256:9ae08770…` with one coordinator and two catalog-compatible workers. The fixture uses literals, VALUES, and derived relations rather than lake scans, so worker registration was checked but these cases do not qualify distributed fragment execution. This closes the clean-image client result-contract gap only; it does not establish broad SQL parity, performance, a cloud deployment, JDBC, or ODBC. Receipt: `evidence/trino-client-contract-clean-release-2027-01-02.json`. The earlier current-source Compose run remains as history in `evidence/trino-client-contract-current-source-2027-01-02.json`; archived workflow report: [Containers run 53244371746](https://github.com/PruthviProdduturi/Kaveon/actions/runs/53244371746). | Run the same contract against a live deployment when available; separately qualify JDBC/ODBC. |
| Exact statistics context answers | Qualified (bounded) | An unfiltered, ungrouped `COUNT(DISTINCT column)` may answer from a source-version-current exact distinct count written by `ANALYZE ... WITH (distinct = true)`. Before profiling, after a source change, or for filtered, grouped, joined, or derived shapes, the Engine scans instead of guessing. Evidence: `docs/qualification/track3-exact-distinct-context-2026-11-03.md`. | Filtered/grouped distinct context answers, broader aggregate sketches, and deployed cloud latency qualification. |
| Upgrade, rollback, and sustained soak | Partial | The local operational harness is implemented and its restore, restart, rollback, receipt-audit, Helm-evidence, and final-summary tests pass (31/31); restore evidence now fails closed if a destination read-back differs from the source digest. Evidence: `docs/qualification/track1-local-operational-harness-2026-10-17.md`. | One immutable live AKS upgrade/rollback run, PostgreSQL-unavailable restart, ADLS backup/restore, and sustained mixed-workload soak with archived receipts. |

The current AKS wire corpus is retained in `docs/qualification/track2-aks-wire-corpus-fetch-percent-current-2026-10-16.md` and its raw JSON. All twelve declared SQL shapes passed twice with identical results on the current immutable `sha256:60de4cf5…` Engine image, with three catalog-compatible workers. The new literal `FETCH FIRST 50 PERCENT ROWS ONLY` case returned 12 rows on both runs. The eleven-shape lateral report remains available for history.

The current release binary also passed a bounded 500k-row extended Trino
differential rerun with 2 workers and 12/12 exact-result cases; this is
correctness evidence only because the harness did not qualify fair performance
comparison (`docs/qualification/trino-differential-release-500k-rerun-2026-10-20.md`).
The local qualification image passed the Docker single-node 200k-row run with
12/12 exact cases; Kaveon was slower in that fair sample, so it is not a
performance-win claim (`docs/qualification/trino-differential-docker-200k-2026-10-20.md`).
A Docker two-worker run now also passes 12/12 exact cases with distributed
stages; performance publication remains separate
(`docs/qualification/trino-differential-docker-2worker-200k-2026-10-20.md`).
The same gate passes at 500k rows and 50k customers with the same 12/12 exact
results (`docs/qualification/trino-differential-docker-2worker-500k-2026-10-20.md`).
The image was rebuilt from the current source and rerun at 200k rows with the
same 12/12 distributed correctness result
(`docs/qualification/trino-differential-docker-current-2worker-200k-2026-10-20.md`).
The same rebuilt image also passes the 500k-row, 50k-customer two-worker gate
with 12/12 exact cases (`docs/qualification/trino-differential-docker-current-2worker-500k-2026-10-20.md`).

## Track 2 — SQL compatibility and types

The large capability row below contains historical evidence pointers from
earlier corpus revisions; the authoritative current corpus is 201 cases as
stated above and enforced by the tracker validator.

`APPROX_MOST_FREQUENT` now has bounded row aggregation for `BIGINT` and
`VARCHAR`; the Trino protocol also coerces `INTEGER` input to the `BIGINT`
overload. The current-source client corpus passes 106/106 exact result and
schema cases against Trino 483. Local three-worker differential coverage
passes global BIGINT/INTEGER, VARCHAR, grouped, and `FILTER` cases across
plain, dictionary, multi-file, partitioned, and clustered layouts. This is
local compatibility evidence, not remote-storage or deployed-cluster
qualification. A current-source release replay additionally passed the three
checked-in standalone signature probes (BIGINT, VARCHAR, and filtered BIGINT)
in three rounds: 9/9 exact results and schemas against Trino 483, with zero
mismatches. Receipt:
`docs/engineering/evidence/trino-approx-most-frequent-current-source-2027-01-02.json`.

  A separate pinned clean-image run passed all 153 cases from the checked-in
  SQL/function and relational differential fixtures against Trino 483, with
  zero declared extensions or mismatches. The fixture uses inline values and
  derived relations, not lake scans; the two-worker topology was ready, but
  these cases do not prove distributed fragment execution. This remains
  fixture-scoped compatibility evidence. Receipt:
  `docs/engineering/evidence/trino-sql-differential-clean-release-2027-01-02.json`.

The T-SQL capability row below includes an older short description of
`PARSENAME`; the current contract supersedes that wording: plain,
bracket-delimited, and double-quoted dotted names are qualified, including
escaped closing delimiters inside delimited segments. See the 201-case corpus
and `track2-tsql-parsename-2026-11-03.md` for the authoritative boundary.

The current working-tree additions include bounded Fabric `ORDER BY ALL`,
expanded to projected expressions in order with ASC-by-default and documented
NULL ordering, plus `GROUP BY ALL` for direct projected columns and aggregate
calls. Computed projections, wildcards, duplicate aliases, and modifiers are
explicitly rejected for the bounded grouping form. Both have exact local and
three-worker tests. `STRING_SPLIT` validates literal and row-varying separators
without changing generic `SPLIT`. `SELECT INTO` fails closed because its
table-creation/write semantics are not implemented; it is no longer silently
accepted as a read. These additions are not yet represented by a committed
corpus pin or a live Fabric differential.

| Capability | State | Current contract | Acceptance evidence still required |
|---|---|---|---|
| Core SELECT surface | Implemented | WHERE, projection (including scalar SELECT statements without `FROM`, top-level and derived `VALUES` relations with column aliases, and typed DATE/TIME literal results), CASE, casts, GROUP BY, `COUNT_IF`, aggregate `FILTER (WHERE ...)` for supported aggregate functions (lowered to null-preserving inputs), bounded GROUPING SETS/CUBE/ROLLUP lowering with `GROUPING()`/`GROUPING_ID()` (including nullable dimensions and all two-key subtotal/grand-total masks in the local/three-worker differential gate; `ROLLUP` subtotal/grand-total evidence is in `docs/qualification/track2-rollup-subtotals-distributed-2026-10-18.md`), HAVING, ORDER BY (including select ordinals), LIMIT/OFFSET, `FETCH … WITH TIES` and literal `FETCH … PERCENT`, DISTINCT, `MIN(DISTINCT x)`/`MAX(DISTINCT x)` extrema semantics, `WIDTH_BUCKET` numeric bucketing with Trino boundary/null behavior, numeric `IS_FINITE`/`IS_INFINITE`/`IS_NAN` predicates, Trino `DATE_ADD`, `DATE_DIFF`, and `DATE_PART` calendar/time units, `DATE_TRUNC`, `DATE_FORMAT`, common trigonometric, hyperbolic, cube-root, Euler-constant, infinity/NaN, and angle-conversion functions, Trino logarithm forms (`LOG(x)`, `LOG(b, x)`, `LOG10`, and `LOG2`), `MOD`, `BITWISE_AND`/`BITWISE_OR`/`BITWISE_XOR`/`BITWISE_NOT`, `TRUNCATE`/`TRUNC`, `FROM_BASE`, `TO_BASE`, NULL semantics, date/time and exact decimal literal paths across distributed fragments. The local/distributed differential corpus also exercises numeric and Decimal128 `ARRAY_SUM`, `ARRAY_AVERAGE`, `ARRAY_CUM_SUM`, `CONCAT_WS`, scalar `CONTAINS`, `REPLACE`, `REGEXP_LIKE`, `REGEXP_EXTRACT`, `REGEXP_SPLIT` with trailing-empty preservation, `REGEXP_COUNT`, and `REGEXP_EXTRACT_ALL`, invalid `TRY_CAST` nulling, timestamp and calendar `DATE_DIFF` units, timestamp truncation and formatting, trigonometric and hyperbolic NULL propagation, logarithm bases, infinity/NaN predicates, integer/float `MOD`, and truncation precision alongside the numeric and date-add cases. `REGEXP_COUNT` and `REGEXP_EXTRACT_ALL` also accept Arrow `LargeUtf8` values and patterns; local evaluator and three-worker evidence is in `docs/qualification/track2-regexp-count-extract-all-large-utf8-2026-10-18.md`. `REGEXP_REPLACE` now accepts LargeUtf8 operands and preserves the source width, with focused local evaluator evidence in `docs/qualification/track2-regexp-replace-large-utf8-2026-10-19.md`. `TRANSLATE` now has the same width-preserving LargeUtf8 behavior with focused local evidence in `docs/qualification/track2-translate-large-utf8-2026-10-19.md`. `REGEXP_LIKE` now accepts LargeUtf8 values and patterns with focused local evidence in `docs/qualification/track2-regexp-like-large-utf8-2026-10-19.md`. `REGEXP_EXTRACT` now preserves LargeUtf8 result width with focused local evidence in `docs/qualification/track2-regexp-extract-large-utf8-2026-10-19.md`. `UPPER`, `LOWER`, `TRIM`, `LTRIM`, `RTRIM`, `CODEPOINT`, and `LENGTH` now preserve or consume LargeUtf8 values through the width-aware mapper/text path with focused local evidence in `docs/qualification/track2-text-mappers-large-utf8-2026-10-19.md`. `SUBSTR`/`SUBSTRING` now preserve LargeUtf8 width and use Unicode-safe character offsets with focused local evidence in `docs/qualification/track2-substr-large-utf8-2026-10-19.md`. `SPLIT_TO_MAP` and `SPLIT_TO_MULTIMAP` now accept LargeUtf8 sources and delimiters with focused local evidence in `docs/qualification/track2-split-map-large-utf8-2026-10-19.md`. `CONCAT`, `CONCAT_WS`, and `||` now preserve LargeUtf8 width with focused local evidence in `docs/qualification/track2-concat-large-utf8-2026-10-19.md`. Scalar `CONTAINS`, `REPLACE`, and `REGEXP_SPLIT` accept Arrow `LargeUtf8` values and patterns; local and three-worker evidence is in `docs/qualification/track2-contains-large-utf8-distributed-2026-10-18.md`, `docs/qualification/track2-replace-large-utf8-distributed-2026-10-18.md`, and `docs/qualification/track2-regexp-split-large-utf8-distributed-2026-10-18.md`. Aggregate FILTER has focused exact evidence across NULL predicates, DISTINCT, AVG, MIN, and MAX in `docs/qualification/track2-aggregate-filter-distributed-2026-10-18.md`; Approximate `COUNT(DISTINCT ...) FILTER` is also covered across layouts and three workers in `docs/qualification/track2-approx-count-distinct-filter-2026-10-18.md`; Scalar and constant-array `APPROX_PERCENTILE(value, fraction) FILTER` forms now preserve their percentile arguments with exact local/three-worker coverage in `docs/qualification/track2-approx-percentile-filter-distributed-2026-10-18.md`; the same corpus compares dictionary/plain, multi-file, partitioned, clustered, and three-worker execution. The current AKS image passes exact-repeat wire coverage for FILTER, GROUPING SETS, FETCH WITH TIES, and literal FETCH PERCENT. The local and partitioned differential corpus also guards `SELECT DISTINCT [actions] ... ORDER BY [actions]` so bracketed numeric identifiers cannot regress into array-function resolution. | Broader differential corpus against the pinned Trino version. |
| T-SQL/Fabric read aliases | Implemented (bounded) | SQL Server/Fabric conveniences lower through the Engine's typed operators, including identifiers, TOP/PERCENT/TIES, statement-stable `GETDATE()`/`SYSDATETIME()`, scalar/date/text functions, strict invariant `PARSE` and safe `TRY_PARSE`, conversion styles, STRING_SPLIT, bounded APPLY, GROUPING SETS/ROLLUP/CUBE, native JSON_VALUE/JSON_QUERY text forms, bounded PERCENTILE_CONT/PERCENTILE_DISC windows, `STRING_AGG(DISTINCT value, literal_separator)` through an exact distinct projection, bounded SQL-standard/Trino `LISTAGG`, and SQL Server `IIF(condition, true_value, false_value)` through searched-CASE lowering. `PARSENAME` supports bounded plain dotted names with part selectors 1–4 and SQL Server null behavior for malformed/empty/out-of-range inputs. DATE_BUCKET now normalizes calendar widths, anchors typed custom origins correctly, and accepts typed TIMESTAMP origins for calendar buckets by converting them to the DATE arithmetic domain. The default read-session prefixes `SET ANSI_NULLS ON`, `SET QUOTED_IDENTIFIER ON`, `SET ANSI_WARNINGS ON`, `SET NOCOUNT ON`, and `SET DATEFIRST 7;` are accepted, while bounded `SET DATEFIRST 1..7` values are encoded into the immutable plan and use the same semantics on every worker. Unsupported untyped or mismatched origin shapes, dynamic APPLY/table-valued forms, unsupported conversion styles, dynamic STRING_SPLIT modes, culture-aware parsing, ambiguous percentile forms, LISTAGG overflow/dynamic-separator/multi-key forms, and other out-of-contract syntax remain explicit rejections. The authoritative corpus and exact distributed evidence are in `engine/qualification/fixtures/tsql-read-compatibility-corpus-2026-10-28.json`, `docs/qualification/tsql-read-compatibility-distributed-2026-10-28.md`, `docs/qualification/track2-tsql-current-timestamp-distributed-2026-11-03.md`, `docs/qualification/track2-tsql-json-text-functions-2026-11-02.md`, `docs/qualification/track2-tsql-percentile-cont-2026-11-02.md`, `docs/qualification/track2-tsql-listagg-2026-11-03.md`, `docs/qualification/track2-tsql-iif-2026-11-03.md`, and `docs/qualification/track2-tsql-parse-invariant-2026-11-04.md`, plus the bounded `FORMATMESSAGE`, `PARSENAME`, default-session-prefix, and custom-DATEFIRST qualification records. This remains an Engine read-compatibility layer, not general Fabric Warehouse parity. | Deployed/cloud and external-client qualification for `PARSENAME`; broader correlated/table-valued APPLY and unqualified external-client/cloud behavior. |
| CTEs and derived tables | Partial | Non-recursive CTEs and derived relations bind through the normal optimizer; repeated CTE references now preserve definition column aliases and per-reference qualifiers through a self join, with exact local/distributed evidence in `docs/qualification/track2-cte-reuse-self-join-2026-10-18.md`. CTE scope also survives a subquery membership reference with exact local/distributed evidence in `docs/qualification/track2-cte-subquery-membership-2026-10-18.md`. Chained CTE dependencies retain aliases through a join with exact local/distributed evidence in `docs/qualification/track2-cte-chained-join-2026-10-18.md`. Nested non-recursive CTE definitions retain their local scope when the enclosing CTE is expanded, with exact local/distributed evidence in `docs/qualification/track2-nested-cte-scope-2026-10-18.md`. CTE expansion now carries a stable definition identity and fails closed on a non-recursive self-reference instead of recursing during planning; inner CTEs that shadow an outer name remain independent, with exact local/distributed evidence in `docs/qualification/track2-cte-shadowing-recursion-guard-2026-10-18.md`. A bounded single-column monotonic integer recursive CTE (`UNION` or `UNION ALL` plus one arithmetic step and finite `<`/`<=`/`>`/`>=` bound) lowers to the existing `SEQUENCE`/`UNNEST` path. The recursive column may be declared in the CTE list or inferred from a single seed projection written `SELECT <integer> AS <name>`; matching `AS` aliases on the recursive projection remain supported. Parser/planner and local/distributed differential coverage is retained, including a bounded deduplicating `UNION` and descending `UNION ALL` recursion regressions (`docs/qualification/track2-recursive-cte-union-2026-10-18.md`, `docs/qualification/track2-recursive-cte-descending-2026-10-18.md`) in `docs/qualification/track2-recursive-cte-inferred-column-2026-10-18.md`. The current AKS image passes exact-repeat non-recursive CTE wire coverage. General recursive graphs, multiple recursive members, recursive joins, nameless seeds, and multi-column recursion remain explicitly rejected. | Broader recursive CTE semantics and deployment qualification. |
| Joins and subqueries | Partial | Equi/residual joins, `JOIN ... USING (...)` for base relations and nested derived scans/explicit projections (including derived `VALUES` relations, derived column-list aliases, dictionary-text, and composite keys), correct inner/outer unqualified wildcard output with right/full-key coalescing, qualified wildcard output, equality-correlated, residual-inner, residual-left-outer, and uncorrelated `LATERAL` derived relations, EXISTS, IN/NOT IN, bounded correlated scalar aggregate/count forms, keyed correlated EXISTS/IN/NOT IN with residual predicates, positive top-level `LIMIT` (including keyed correlated `IN`/`NOT IN`, where membership is existential, ordered membership with hidden sort projections, ungrouped correlated scalar aggregates, and one-column non-aggregate scalar relations), one-column scalar `LIMIT 0` null-row lowering, positive `OFFSET` over ungrouped scalar aggregates as NULL, zero-row `LIMIT 0` for correlated `IN`/`NOT IN` empty-set lowering, no-op `OFFSET 0`, bounded positive `OFFSET` with one or more equality correlations and no residual inside correlated `EXISTS`/`NOT EXISTS`, and one-column non-aggregate scalar `OFFSET … LIMIT` (ordered and unordered) forms. Uncorrelated scalar subqueries nested in scalar function arguments and `CASE` branches now lower through the existing single-row relation path, with exact local/three-worker evidence in `docs/qualification/track2-scalar-subquery-function-2026-10-18.md`. Composite equality-key positive `OFFSET` has exact local/three-worker coverage in `docs/qualification/distributed-correlated-composite-offset-2026-10-18.md`; non-equality residual OFFSET remains explicitly unsupported because its cardinality is outer-row dependent. Correlated scalar `UNION ALL` branches with a shared equality key now normalize their carried aliases and lower through deterministic per-key `ROW_NUMBER()` paging; exact local/three-worker evidence is in `docs/qualification/track2-correlated-scalar-union-limit-2026-10-18.md`. `NOT IN` now preserves Trino's NULL-aware anti-join semantics across worker partitions by broadcasting the right-side relation; exact local/distributed evidence is in `docs/qualification/track2-not-in-null-subquery-2026-10-18.md`. The derived `VALUES` regression also covers a NULL probe row and verifies the complete three-valued result on three workers (`docs/qualification/track2-distributed-not-in-null-values-2026-10-18.md`). Keyed correlated `NOT IN` now removes NULL correlation keys before membership evaluation, so unrelated NULLs do not poison outer rows; exact local/distributed evidence is in `docs/qualification/track2-correlated-not-in-null-key-2026-10-18.md`. Correlated `NOT IN` residual membership now has exact local/distributed coverage, including residual-failing and NULL-key rows (`docs/qualification/track2-correlated-not-in-residual-2026-10-18.md`). Correlated `IN` residual membership now has exact local/distributed coverage with existential duplicate handling, residual rejection, and NULL-key rows (`docs/qualification/track2-correlated-in-residual-2026-10-18.md`). Equality-correlated scalar `OFFSET n LIMIT 1` now uses per-key `ROW_NUMBER()` paging, with focused local/distributed evidence in `docs/qualification/track2-correlated-scalar-offset-2026-10-18.md`; the ordered scalar `OFFSET 1 LIMIT 1` form also has exact local/distributed coverage (`docs/qualification/track2-correlated-scalar-ordered-offset-limit-2026-10-18.md`); residual correlations and broader Apply shapes remain rejected. Statically single-row scalar literals such as `SELECT (SELECT 42)` are supported. These bounded correlated shapes are covered by the local/distributed differential sweep and lower to semi/anti, grouped, or per-key ranked joins through the binder. FULL JOIN USING now has exact distributed coverage for matched, unmatched, and SQL NULL keys (`docs/qualification/track2-full-join-using-null-keys-2026-10-18.md`). USING is lowered to qualified equality keys; unqualified `*` emits one merged key while `relation.*` keeps only that relation's columns. Derived scans, explicit projections, derived `VALUES` column aliases, and derived column-list aliases preserve relation qualifiers through qualified projections and have local/distributed regressions; nested wildcard, equality-correlated, residual-inner, residual-left-outer, and uncorrelated lateral relations are covered; the residual correlated `LATERAL ... USING` regressions have focused local/distributed evidence in `docs/qualification/track2-residual-correlated-lateral-using-2026-10-18.md`. Correlated `LEFT JOIN LATERAL ... ON` null extension has exact three-worker evidence in `docs/qualification/track2-correlated-left-lateral-on-distributed-2026-10-18.md`. Equality-correlated `EXISTS` with positive `OFFSET` has exact local/distributed evidence in `docs/qualification/track2-correlated-exists-offset-distributed-2026-10-18.md`. Correlated ungrouped scalar aggregate `OFFSET` null-row lowering has exact three-worker evidence in `docs/qualification/track2-correlated-scalar-aggregate-offset-distributed-2026-10-18.md`. | Positive correlated `OFFSET` with residual correlations, multi-column scalar limits, unbounded or `OFFSET`-only non-aggregate scalar forms, residual or unordered UNION branches, nested/lateral composite USING inputs with per-row paging, correlated lateral limits, and deeper nested/lateral shapes. |
| Set operations | Implemented | UNION, INTERSECT, EXCEPT, including ALL forms, with exact local/distributed tests, including array, map, and composite-row cases plus typed DATE, TIMESTAMP, DECIMAL, narrow integer/Float32, and LargeUtf8 set keys. DISTINCT and set-operation keys have deterministic canonical handling for nested arrays, maps, and rows. Projected-key `UNION DISTINCT`, `INTERSECT`, `EXCEPT`, `INTERSECT ALL`, and `EXCEPT ALL`, including stable aliased expressions, now hash-partition branches so set evaluation runs across workers; mismatched projections retain the single-task fallback. | Broader external-client and complex-type differential coverage. |
| Windows and QUALIFY | Partial | ROW_NUMBER, RANK, DENSE_RANK, NTILE, PERCENT_RANK, CUME_DIST, NTH_VALUE, value-window `IGNORE NULLS` (including offset skipping for LAG/LEAD and frame filtering for FIRST/LAST/NTH_VALUE), aggregate windows, `ROWS`/`RANGE`/bounded `GROUPS` frames, including positive literal `INTERVAL ... DAY` bounds over `DATE` ordering with exact local/three-worker evidence in `docs/qualification/track2-window-date-range-interval-day-distributed-2026-10-18.md`, Fixed-duration `INTERVAL '<n>' SECOND` bounds over `TIMESTAMP` ordering now have exact local/three-worker evidence (`docs/qualification/track2-window-timestamp-range-interval-2026-10-18.md`), named-window declarations and chained references, and the qualified QUALIFY shape; the current differential gate covers exact local/distributed results for partitioned and unpartitioned ordering plus the value-window modifier cases. A focused three-worker `LAG IGNORE NULLS` qualification with a deterministic peer tie breaker is recorded in `docs/qualification/track2-window-lag-ignore-nulls-distributed-2026-10-18.md`. Partitioned `LAG`/`LEAD` now also have exact local/distributed evidence for literal defaults, nullable values, explicit `ROWS` clauses, deterministic multi-column ordering, and both NULL treatments (`docs/qualification/track2-window-lag-lead-defaults-distributed-2026-10-18.md`). Partitioned `ROW_NUMBER` filtered by `QUALIFY` has exact local/distributed evidence in `docs/qualification/track2-window-qualify-row-number-distributed-2026-10-18.md`. A bounded partitioned aggregate `ROWS` frame has exact local/distributed evidence in `docs/qualification/track2-window-sum-rows-frame-distributed-2026-10-18.md`. A bounded partitioned aggregate `GROUPS` frame now has exact local/distributed evidence in `docs/qualification/track2-window-groups-frame-distributed-2026-10-18.md`. Unpartitioned `FIRST_VALUE IGNORE NULLS` has focused three-worker evidence in `docs/qualification/track2-window-first-value-ignore-nulls-distributed-2026-10-18.md`. Unpartitioned `LEAD` with offset, NULL skipping, and a literal default has exact distributed evidence in `docs/qualification/track2-window-lead-ignore-nulls-default-distributed-2026-10-18.md`. The current AKS image passes exact-repeat partitioned frame and partitioned `ROW_NUMBER()` plus `QUALIFY` wire cases. | Full modifier and distributed-window corpus. |
| Arrays | Partial | Typed numeric, text, boolean, temporal, decimal, nested-list, and bounded array-function paths, including Boolean ARRAY_MIN/ARRAY_MAX extrema with NULL-element handling (`docs/qualification/track2-array-extrema-boolean-2026-10-18.md`), including mixed integer-width ARRAY promotion to BIGINT (`docs/qualification/track2-array-mixed-integer-widths-2026-10-18.md`) and integer-plus-DOUBLE/REAL promotion to DOUBLE (`docs/qualification/track2-array-integer-double-coercion-2026-10-18.md`, `docs/qualification/track2-array-integer-real-coercion-2026-10-18.md`), plus UINT32-plus-BIGINT promotion to BIGINT (`docs/qualification/track2-array-uint32-bigint-coercion-2026-10-18.md`) and DECIMAL-plus-REAL/DOUBLE promotion to DOUBLE (`docs/qualification/track2-array-decimal-real-coercion-2026-10-18.md`, `docs/qualification/track2-array-decimal-double-coercion-2026-10-18.md`), with UINT64-to-BIGINT overflow fail-closed behavior (`docs/qualification/track2-array-uint64-bigint-overflow-2026-10-18.md`), including `ARRAY_REMOVE`, `ARRAY_UNION`, `ARRAY_INTERSECT`, `ARRAY_EXCEPT`, `ARRAY_FIRST`/`ARRAY_LAST` including predicate lambdas (`docs/qualification/track2-array-first-last-predicates-2026-10-19.md`), `EUCLIDEAN_DISTANCE` and `DOT_PRODUCT` with equal-length typed DOUBLE vectors (`docs/qualification/track2-array-vector-metrics-2026-10-19.md`), `ARRAY_MIN`, `ARRAY_MAX` for regular and large narrow/wide integer and Float32/Float64 lists plus temporal time/timestamp units, `ARRAY_SUM` and `ARRAY_AVERAGE` (including Decimal128 precision/scale preservation for sums, UInt64 sum/average inputs with checked signed-result overflow, null-aware empty/all-null behavior, and checked integer/decimal overflow), `ARRAY_CUM_SUM` (including UInt64 inputs with checked signed-result overflow, Trino null-tail behavior, and checked integer/decimal overflow semantics), `ARRAY_NGRAMS` (overlapping windows and oversized-input behavior), bounded `COMBINATIONS` with typed nested-array output and NULL/zero-cardinality semantics (`docs/qualification/track2-array-combinations-2026-10-19.md`), variadic `ARRAY_CONCAT`, `ARRAY_APPEND`, `ARRAY_PREPEND`, and `ARRAY_REMOVE` for temporal Time32/Time64 elements, `ARRAY_REVERSE` and `ARRAY_SLICE` for temporal Time32/Time64 elements, `CONTAINS`, null-safe `CONTAINS_SEQUENCE`, `TRIM_ARRAY`, `ARRAY_SPLIT_INTO_CHUNKS`, `ARRAY_HISTOGRAM` for signed/unsigned integer, floating-point, decimal, boolean, date, temporal time/timestamp, and UTF-8 elements, preserving `LargeUtf8` map-key width (`docs/qualification/track2-array-histogram-large-utf8-2026-10-19.md`), `ZIP`, bounded two-array `ZIP_WITH` with two-parameter lambdas and typed NULL padding (`docs/qualification/track2-zip-with-2026-10-19.md`), one-parameter boolean `FILTER(array, lambda)` with NULL-as-false semantics (`docs/qualification/track2-array-filter-2026-10-19.md`), three-valued `ALL_MATCH`, `ANY_MATCH`, and `NONE_MATCH` predicates (`docs/qualification/track2-array-match-lambdas-2026-10-19.md`), one-parameter `TRANSFORM(array, lambda)` with typed result inference and NULL preservation (`docs/qualification/track2-array-transform-2026-10-19.md`), bounded scalar `REDUCE(array, initial, input_lambda, output_lambda)` with two-parameter accumulation and one-parameter finalization (`docs/qualification/track2-array-reduce-2026-10-19.md`), scalar-cast `ARRAY_JOIN`, including native `LargeList<LargeUtf8>` handling (`docs/qualification/track2-array-join-large-utf8-2026-10-18.md`), `ARRAY_POSITION` over regular and large primitive lists including Large UInt8/UInt16, Float32/REAL, `UInt64`, and temporal time/timestamp units, `ARRAY_SORT` for regular and large narrow/wide integer and Float32/Float64 lists plus temporal time/timestamp units, plus orderable nested list/ROW elements with NULL-last ordering, `ARRAY_SORT_DESC` over the same element types with Trino NULL-last placement in both directions (descending is not the ascending result reversed), temporal-unit and NULL-safe nested `ARRAY_DISTINCT` equality for ROW/array/map elements, including nested-array structural deduplication (`docs/qualification/track2-array-distinct-nested-arrays-2026-10-18.md`) and `LargeList<LargeUtf8>` offset/child-width preservation (`docs/qualification/track2-array-distinct-large-utf8-2026-10-19.md`), null-aware `ARRAYS_OVERLAP` (including regular and large narrow/wide integer, Float32/Float64, temporal time/timestamp units, and LargeList Decimal128 and LargeUtf8 lists (`docs/qualification/track2-arrays-overlap-large-utf8-2026-10-18.md`), nested ROW/array element comparisons, and three-valued NULL results), `ARRAY_HAS_DUPLICATES` for text and unique primitive arrays (`docs/qualification/track2-array-has-duplicates-text-2026-10-18.md`), one-based and negative `ELEMENT_AT` indexing for both regular and large Arrow lists. The local/distributed differential sweep covers these variadic concat, append/prepend, nested-row sort, set, extrema, membership, trim, chunking, histogram, n-gram, sum/average/cumulative-sum, and zip-padding functions with exact results. The local evaluator and in-process three-worker fragment path qualify bounded nested ARRAY_REPEAT for ARRAY<bigint>; local coverage includes null inner-list and zero-count behavior, while distributed coverage verifies repeated inner-list boundaries without flattening. External-client wire and larger cloud/AKS qualification remain open (see docs/qualification/track2-array-repeat-nested-2026-10-18.md). The current AKS image also passes the distributed `SELECT DISTINCT year ... ORDER BY year` regression that previously surfaced `unknown scalar function: ARRAY`. Focused evidence is retained in `docs/qualification/track2-array-overlap-uint64-2026-10-16.md`, `docs/qualification/track2-array-overlap-nested-null-2026-10-16.md`, `docs/qualification/track2-array-overlap-narrow-types-2026-10-17.md`, `docs/qualification/track2-array-overlap-large-decimal-2026-10-17.md`, `docs/qualification/track2-array-overlap-temporal-types-2026-10-17.md`, `docs/qualification/track2-array-extrema-temporal-types-2026-10-17.md`, `docs/qualification/track2-array-sort-temporal-types-2026-10-17.md`, `docs/qualification/track2-array-position-temporal-types-2026-10-17.md`, `docs/qualification/track2-array-position-large-uint8-2026-10-18.md`, `docs/qualification/track2-array-position-large-uint16-2026-10-18.md`, `docs/qualification/track2-array-distinct-temporal-types-2026-10-17.md`, `docs/qualification/track2-date-part-timestamp-units-2026-10-17.md`, `docs/qualification/track2-array-sort-uint64-2026-10-17.md`, `docs/qualification/track2-array-sort-nested-row-2026-10-17.md`, `docs/qualification/track2-array-sort-narrow-types-2026-10-17.md`, `docs/qualification/track2-array-extrema-uint64-2026-10-17.md`, `docs/qualification/track2-array-extrema-narrow-types-2026-10-17.md`, `docs/qualification/track2-array-position-large-uint64-2026-10-17.md`, `docs/qualification/track2-array-distinct-nested-null-2026-10-17.md`, `docs/qualification/track2-array-distinct-map-null-2026-10-17.md`, and `docs/qualification/track2-array-sort-desc-2026-10-18.md`. The differential sweep now compares `ARRAY_SORT_DESC` across dictionary, plain, multi-file, partitioned, and clustered Parquet layouts and the in-process three-worker fragment path; the Trino-compatible HTTP route also verifies prepared-statement submission, result paging, typed array JSON, and NULL-last ordering. | Remaining map ordering (not an orderable Trino type), other complex elements, full Trino function coverage, and a live external pinned-Trino differential run for `ARRAY_SORT_DESC`. |
| Maps and rows | Partial | SQL `MAP(scalar, ARRAY(scalar))` casts now reach the recursive evaluator, with exact nested BIGINT/Decimal128 types and NULL/empty-array preservation in local and three-worker execution (`docs/qualification/track2-map-cast-scalar-array-values-2026-10-18.md`). Bounded nested-array MAP values now recurse through both list levels, preserving exact offsets and typed values in local and three-worker execution (`docs/qualification/track2-map-nested-array-cast-2026-10-18.md`). Missing-key `MAP_CONTAINS_KEY`/`MAP_ELEMENT_AT` lookup now has exact distributed coverage (`docs/qualification/track2-map-lookup-missing-key-2026-10-18.md`). Comparable ROW map-key lookup now uses recursive equality for both functions, with exact local/three-worker evidence (`docs/qualification/track2-map-row-key-lookup-distributed-2026-10-18.md`). Typed ROW/MAP construction (including small `LargeList` inputs, primitive numeric keys, date keys, temporal Time64 keys, timestamp keys with and without timezone metadata, and Decimal128 keys), lookup through `ELEMENT_AT`, `MAP_CONTAINS_KEY`, and `MAP_ELEMENT_AT` (including `Int32`, `UInt64`, `LargeUtf8`, and Time64 map keys), Trino-compatible `MAP_CONTAINS_KEY` (with the legacy `CONTAINS_KEY` alias), chained nested-map subscript access with exact distributed evidence (`docs/qualification/track2-nested-map-subscript-2026-10-18.md`), one-based `ROW[index]` subscripting with constant-index validation and NULL-parent propagation (`docs/qualification/track2-row-subscript-2026-10-18.md`), three-valued equality, null-safe equality for nested arrays/maps/rows, lexicographic ordered comparison for primitive-compatible ROW fields with NULL-field and NULL-parent propagation (`docs/qualification/track2-row-ordered-comparison-2026-10-18.md`), `CARDINALITY`, `MAP_FROM_ENTRIES` (including small `LargeList` entry arrays and temporal Time64 keys, with duplicate-key and NULL-key rejection qualified in `docs/qualification/track2-map-from-entries-duplicate-keys-2026-10-18.md` and `docs/qualification/track2-map-from-entries-null-keys-2026-10-18.md`), variadic `MAP_CONCAT` for temporal and primitive key types with rightmost replacement semantics, typed NULL map casts with local/three-worker NULL propagation evidence (`docs/qualification/track2-map-concat-null-input-2026-10-18.md`), including temporal `DATE`/`TIMESTAMP` map cast members in UNNEST (`docs/qualification/track2-unnest-typed-null-temporal-map-schema-2026-10-18.md`), map entries/concat, bounded `MAP_FILTER` with two-parameter predicates and NULL-map preservation (`docs/qualification/track2-map-filter-2026-10-19.md`), bounded `TRANSFORM_VALUES` with typed value inference and key/offset preservation (`docs/qualification/track2-transform-values-2026-10-19.md`), bounded `TRANSFORM_KEYS` with typed key inference and duplicate/NULL-key rejection (`docs/qualification/track2-transform-keys-2026-10-19.md`), bounded `MAP_ZIP_WITH` with three-parameter lambdas, left-order key union, typed NULL padding, and distributed differential evidence (`docs/qualification/track2-map-zip-with-2026-10-19.md`), nested materialization. `ROW_FIELD` dereference now resolves field names case-insensitively and propagates a NULL parent ROW to a NULL child value, matching Trino semantics for nullable nested structs (`docs/qualification/track2-row-field-case-insensitive-2026-10-18.md`), and projection schema inference resolves direct, nested, and MAP-to-ROW selected child types from the STRUCT schema even when a fragment has no rows (`docs/qualification/track2-row-field-null-parent-2026-10-18.md`, `docs/qualification/track2-map-row-value-dereference-2026-10-18.md`). `IS [NOT] DISTINCT FROM` now uses a recursive evaluator path so NULL fields remain two-valued at every nested level. The distributed differential corpus also covers `UNNEST(MAP_VALUES(...))` with exact value rows (`docs/qualification/track2-unnest-map-values-2026-10-18.md`). A focused three-worker null-safe comparison regression covers reordered maps, NULL values, and nested ROW maps (`docs/qualification/track2-map-row-null-safe-comparison-distributed-2026-10-18.md`). Nested ROW lexicographic ordering and NULL propagation have exact distributed evidence in `docs/qualification/track2-nested-row-ordered-comparison-distributed-2026-10-18.md`. The differential corpus now covers two-map and three-map `MAP_CONCAT` replacement semantics, `MAP_FROM_ENTRIES`, map cardinality, key projection, timezone-bearing timestamp lookup, null-safe array/map/row equality, and ordered ROW comparison with exact local/distributed results, including nested orderable ROW leaves (`docs/qualification/track2-row-nested-ordering-2026-10-18.md`). | Broader dereference, nested complex-type ordering, broader nested-map casts and external-client/cloud qualification. MAP ordering remains intentionally unsupported because MAP is not orderable in Trino. |
| JSON | Partial | `JSON_ARRAY` scalar construction with NULL preservation, explicit `NULL ON NULL`, and `ABSENT ON NULL`, `JSON_OBJECT(key : value, ...)` and `key VALUE value` construction (plus the bounded comma-pair form), NULL values, explicit `NULL ON NULL`, `ABSENT ON NULL`, and fail-closed null/duplicate keys, JSON extraction, scalar extraction, `JSON_QUERY`/`JSON_VALUE` aliases, `JSON_EXISTS`, `lax`/`strict` SQL/JSON path prefixes, including multi-whitespace separators, with exact local/distributed evidence in `docs/qualification/track2-json-path-mode-prefixes-2026-10-18.md` and `docs/qualification/track2-json-path-mode-whitespace-2026-10-18.md`, dotted member paths including quoted dot member names such as `$\."a.b\".value` and escaped quotes, quoted-bracket paths, standard short and \\uXXXX escapes in quoted member names, including valid UTF-16 surrogate pairs with malformed pairs rejected (`docs/qualification/track2-json-path-surrogate-pairs-2026-10-18.md`), array wildcards (`[*]`) and inclusive bounded ranges (`[start to end]`) over narrow and large UTF-8 values, array length/contains across supported integer, floating-point, and Decimal128 needles, size, canonical `JSON_FORMAT` over narrow and large UTF-8 values, zero-based/negative-index `JSON_ARRAY_GET`, and typed materialization, including `LargeUtf8` JSON parsing. Typed `JSON_VALUE(... RETURNING BOOLEAN)` also has exact local/three-worker coverage for true, false, and JSON null (`docs/qualification/track2-json-returning-boolean-distributed-2026-10-18.md`). Typed `JSON_VALUE(... RETURNING DOUBLE)` now has the same exact coverage for fractional values and JSON null (`docs/qualification/track2-json-returning-double-distributed-2026-10-18.md`). Typed `JSON_VALUE(... RETURNING REAL)` now preserves Trino single-precision Float32 rounding and JSON null, with exact local/three-worker evidence in `docs/qualification/track2-json-returning-real-distributed-2026-10-18.md`. The distributed corpus now also qualifies scalar `JSON_VALUE(... RETURNING VARCHAR)` against the local evaluator with exact three-worker results (`docs/qualification/distributed-json-typed-varchar-2026-10-18.md`). `JSON_PARSE(...)` and the typed `JSON '…'` literal form are implemented and pass bounded AKS wire probes; the differential corpus now also covers exact JSON parse/format, scalar `JSON_VALUE`, typed `JSON_VALUE(... RETURNING BIGINT)`, typed `JSON_VALUE(... RETURNING DECIMAL(10, 2))`, typed `JSON_QUERY(... RETURNING JSON)`, quoted-dot member extraction, `JSON_EXISTS` present/missing paths, object and wildcard `JSON_QUERY`, JSON array/object construction, explicit JSON null clauses, and parsed-array-length results across storage layouts, plus Decimal128 and NULL-needle `JSON_ARRAY_CONTAINS` (`docs/qualification/track2-json-array-contains-decimal-null-2026-10-18.md`) and container/scalar/JSON-null `JSON_SIZE` (`docs/qualification/track2-json-size-container-scalar-null-2026-10-18.md`). The distributed `JSON_ARRAY_CONTAINS` regression now qualifies false for valid object input (`docs/qualification/track2-json-array-contains-non-array-2026-10-18.md`). The distributed `JSON_ARRAY_LENGTH` regression now qualifies array cardinality plus NULL for valid object and JSON-null inputs (`docs/qualification/track2-json-array-length-non-arrays-2026-10-18.md`). The bounded `RETURNING` forms lower to typed casts for TINYINT, SMALLINT, BIGINT, INTEGER, DOUBLE, REAL, BOOLEAN, VARCHAR, DATE, TIMESTAMP, TIMESTAMP WITH TIME ZONE, JSON, and Decimal128-compatible DECIMAL(precision, scale) pairs with precision 1–38 and scale no greater than precision; typed literal `DEFAULT` actions use the same cast path, including `JSON_QUERY(... RETURNING JSON)` object defaults for empty and malformed documents with exact local/distributed evidence in `docs/qualification/track2-json-query-typed-default-2026-10-18.md`, `docs/qualification/track2-json-query-typed-error-default-2026-10-18.md`, and `docs/qualification/track2-json-typed-default-2026-10-18.md`; unsupported bounds and types remain explicitly rejected. Evidence: `docs/qualification/track2-json-returning-decimal-2026-10-18.md`, `docs/qualification/track2-json-returning-narrow-integers-2026-10-18.md`, `docs/qualification/track2-json-returning-date-2026-10-18.md`, and `docs/qualification/track2-json-returning-timestamp-2026-10-18.md`, `docs/qualification/track2-json-returning-timestamp-with-timezone-2026-10-18.md`, and the distributed array-range `RETURNING JSON` regression in `docs/qualification/track2-json-query-range-returning-distributed-2026-10-18.md`. `ON EMPTY NULL` and `ON ERROR NULL` are accepted for `JSON_VALUE`/`JSON_QUERY` and preserve the evaluator's existing NULL behavior; an all-`ERROR` combination (`ON EMPTY ERROR`/`ON ERROR ERROR`) lowers to a strict evaluator path that fails on empty/error results, including typed `RETURNING` casts. Literal string, numeric, boolean, and NULL `ON EMPTY DEFAULT`/`ON ERROR DEFAULT` actions are accepted for untyped `JSON_VALUE`/`JSON_QUERY`, with malformed documents distinguished from valid empty results; malformed SQL/JSON paths route to the ON ERROR default while valid missing members route to the ON EMPTY default, with exact local/three-worker evidence in `docs/qualification/track2-json-default-malformed-path-2026-10-18.md`; unsupported expressions and mixed NULL/ERROR/DEFAULT combinations remain explicitly rejected. Evidence: `docs/qualification/track2-json-default-literals-2026-10-18.md` and the exact three-worker empty-path default regression in `docs/qualification/track2-json-default-distributed-2026-10-18.md`. `FORMAT` and full unique-key clause semantics remain outside this bounded constructor surface. `JSON_EXISTS` also applies its `ON ERROR` action to malformed runtime paths while preserving FALSE for valid missing members; exact local/three-worker evidence is in `docs/qualification/track2-json-exists-malformed-path-2026-10-18.md`. | Full coercion rules, complete JSON path semantics, and broader external-client differential coverage. |
| Row-producing UNNEST | Partial | `UNNEST(ARRAY[...], ...)`, direct `UNNEST(MAP(keys, values))`, `SEQUENCE(start, stop[, step])` (including Trino's inferred descending unit step when `start > stop`, with exact local/three-worker evidence in `docs/qualification/track2-unnest-sequence-descending-default-2026-10-18.md`), and the supported array-valued functions `ARRAY_APPEND`, `ARRAY_CONCAT`, `ARRAY_DISTINCT`, `ARRAY_FLATTEN`, `ARRAY_PREPEND`, `ARRAY_REMOVE`, `ARRAY_REPEAT` and Trino-compatible `REPEAT(array, count)`, including scalar Decimal128 values (`docs/qualification/track2-array-repeat-decimal-2026-10-18.md`), `ARRAY_REVERSE`, `ARRAY_SLICE`, `ARRAY_SORT`, `ARRAY_ZIP`, `MAP_KEYS`, `MAP_VALUES`, and `MAP_ENTRIES` in `FROM` expand constant arrays locally and through the fragment planner; direct maps are normalized to the existing `MAP_ENTRIES` list-of-row representation, while `MAP_ENTRIES` row elements and `ARRAY[ROW(...)]` elements can be aliased into separate key/value or struct-field columns, preserving parent ROW nullability. Nested array elements remain one list-valued row through exchange, with exact local/distributed evidence in `docs/qualification/track2-unnest-nested-arrays-2026-10-18.md`. The equivalent constant `CROSS JOIN LATERAL UNNEST(...)` function form is also lowered. `CROSS JOIN LATERAL UNNEST(ARRAY[row.array_col, ...])` and correlated `SEQUENCE` expressions evaluate each array against each input batch, repeat left rows, null-pad multiple arrays to the longest input, and preserve one-based `WITH ORDINALITY` or zero-based `WITH OFFSET` (using the dialect-supported offset alias form). Correlated `UNNEST(MAP(...))` now expands each per-row map into aliased key/value columns, including when zipped with another array, with the same null-padding and ordinality behavior. Direct `UNNEST(ARRAY_HISTOGRAM(...))` now expands the result map into key/value columns (`docs/qualification/track2-unnest-array-histogram-2026-10-18.md`). Correlated `UNNEST(MAP_VALUES(...))` now has exact distributed coverage with per-left-row evaluation and one-based ordinality (`docs/qualification/track2-unnest-correlated-map-values-2026-10-18.md`). Correlated `UNNEST(MAP_KEYS(...))` now has exact local/distributed coverage with per-left-row evaluation and one-based ordinality (`docs/qualification/track2-unnest-correlated-map-keys-2026-10-18.md`). Correlated `UNNEST(MAP_ENTRIES(...))` now has exact local/distributed coverage for per-left-row key/value entry expansion and one-based ordinality (`docs/qualification/track2-unnest-correlated-map-entries-2026-10-18.md`), including multi-input zip and NULL padding (`docs/qualification/track2-unnest-correlated-map-entries-zip-2026-10-18.md`). The parser routes correlated lateral UNNEST through its table-shaped AST, so ordinality and offset are retained. A two-level correlated lateral UNNEST chain now has exact local/distributed evidence (`docs/qualification/track2-nested-correlated-lateral-unnest-2026-10-18.md`), including a ROW-valued intermediate relation and nested field projection (`docs/qualification/track2-nested-row-correlated-lateral-unnest-2026-10-18.md`). A correlated `LEFT JOIN LATERAL UNNEST(...) ... ON TRUE` now retains an outer row for an empty or NULL array, with NULL element and NULL ordinality, through local and three-worker execution (`docs/qualification/track2-unnest-left-lateral-empty-2026-10-18.md`). Local and distributed exact-result regressions cover correlated arrays, correlated sequences, correlated/direct maps, mixed map/array inputs, array-function input, map-key/map-entry input, ordinality, offset, and NULL padding. Typed NULL array inputs now preserve the longest sibling row count and NULL-pad through local and three-worker UNNEST (`docs/qualification/track2-unnest-typed-null-array-padding-2026-10-18.md`). A standalone typed NULL array also binds its VARCHAR output schema and returns an empty local/three-worker relation (`docs/qualification/track2-unnest-typed-null-array-empty-schema-2026-10-18.md`). Typed NULL MAP casts now bind key/value output schema and return an empty local and three-worker relation, including temporal DATE/TIMESTAMP and bounded DECIMAL(p,s)/NUMERIC(p,s) map cast members; decimal key/value precision and scale also survive NULL padding alongside a sibling array. Exact evidence is in `docs/qualification/track2-unnest-typed-null-map-schema-2026-10-18.md`, `docs/qualification/track2-unnest-typed-null-temporal-map-schema-2026-10-18.md`, and `docs/qualification/track2-unnest-typed-null-decimal-map-schema-2026-10-18.md`. `ARRAY_SORT(array, comparator)` now supports two-parameter lambdas with the exact Trino `-1`, `0`, or `1` non-NULL comparator contract, including captured outer-row columns; lambda bodies are serialized in the plan and evaluated with bound element values through local and three-worker differential coverage. Arbitrary table-function expressions and broader nested/lateral shapes remain unsupported (`docs/qualification/track2-array-sort-comparator-2026-10-19.md`). | Correlated/lateral table-function combinations beyond the allow-listed array expressions and the remaining Trino shape corpus. |
| Prepared statements | Qualified (bounded) | SQL PREPARE/EXECUTE/DEALLOCATE, Trino prepared headers, typed scalar/array/map binding, DESCRIBE INPUT/OUTPUT, ownership isolation; the current immutable AKS image passes the external wire lifecycle and exact distributed result gate. | Broader external-client and complex-type qualification remains open. |
| Parameters | Implemented (declared surface) | Positional, repeated positional, named, nested arrays and string-keyed maps bind without SQL interpolation. Positional `?` and `$n` styles are mutually exclusive, so mixed client bindings fail before planning instead of silently assigning different ordinals; the rejection is covered in `docs/qualification/track2-parameter-placeholder-style-2026-10-18.md`. | Differential coverage from external Trino clients. |
| Native DML | Partial | Typed multi-row product-record DML and transaction visibility are supported on the declared product tables. The `kaveon.product.typed_rows` facade supports revisioned typed-row create/update/delete with owner isolation, replay-safe `ON CONFLICT DO NOTHING`, and bounded `ON CONFLICT (id) DO UPDATE SET document_json = excluded.document_json` (or direct `CAST(excluded.document_json AS JSON)`) with table identity preservation; the conventional `<product_table>_pkey` named target is an equivalent bounded identity form. A literal `document_json` assignment (including `CAST(literal AS JSON)`) is also accepted on the conflict/update path; new rows still use the VALUES document (`docs/qualification/track2-native-dml-conflict-literal-2026-11-03.md`). Arbitrary typed schemas and assignments remain outside the contract. Product `UPDATE` also accepts a literal `CAST('<json>' AS JSON)` document assignment and reuses the same validation/CAS/publication path (`docs/qualification/track2-native-dml-json-typed-update-2026-11-03.md`). Product INSERT resolves `id` and `document_json` by column name, so either column order is accepted while duplicate, missing, unknown, and extra columns fail closed (`docs/qualification/track2-native-dml-insert-column-order-2026-10-18.md`). A bounded constant `INSERT ... SELECT` form is also supported: one projection of literal `id` and `document_json`, with no `FROM`, CTE, modifiers, or source scan (`docs/qualification/track2-native-dml-insert-select-constant-2026-10-18.md`). A bounded source-backed form now copies direct `id, document_json` projections from one same-kind `kaveon.product` table under the pinned snapshot, optionally narrowed by a literal `id IN (...)` list, with owner isolation and a 1,000-row cap (`docs/qualification/track2-native-dml-insert-select-source-2026-10-28.md`). Product-record `RETURNING id, revision` and `RETURNING *` now apply to revision-checked `UPDATE` and `DELETE`; staged `document_json` is returned for product and typed-row create/update/upsert/delete from the same CAS snapshot (`docs/qualification/track2-native-dml-returning-document-2026-10-29.md`). Savepoints, bounded conflict upserts, and bounded `MERGE` update-or-insert, delete-or-insert, matched-delete-only, unmatched-insert-only, and not-matched-by-source literal-update batches (up to 1,000 source rows/expanded targets) are qualified by parser and transaction API tests. MERGE assignments accept either the unqualified `document_json` target or the declared target alias (`target.document_json`); mismatched qualifiers remain rejected (`docs/qualification/track2-native-dml-merge-2026-10-28.md`, `docs/qualification/track2-native-dml-merge-not-matched-by-source-update-2026-11-03.md`). | General typed lake-table DML, cross-kind or lake-source INSERT ... SELECT, arbitrary constraints, general `MERGE`, non-primary-key named constraints, conflict predicates, arbitrary typed assignments, cross-kind/lake source-copy document projections in `RETURNING`, and broader transactional SQL. |
The bounded source-backed product `INSERT ... SELECT` contract also accepts
the direct typed document projection `CAST(document_json AS JSON)`, reusing
the same pinned-snapshot owner filter and conflict/CAS path. Arbitrary source
expressions remain rejected. Evidence:
`docs/qualification/track2-native-dml-insert-select-source-2026-10-28.md`.

The bounded product conflict-upsert contract also accepts literal `WHERE TRUE`
or the equivalent `WHERE id = excluded.id` identity predicate as a semantic
no-op; both lower to the same revision/CAS path and are qualified in
`docs/qualification/track2-native-dml-conflict-where-true-2026-11-03.md`.
Other conflict predicates remain outside the contract.

The bounded product DML contract also accepts `UPDATE`/`DELETE` with a unique
literal `id IN (...)` list and one positive revision CAS predicate, expanding
up to 1,000 owner-isolated commands under one transaction. Evidence:
`docs/qualification/track2-native-dml-id-list-cas-2026-11-02.md`.

The same product-record boundary now also qualifies a bounded source-backed
`UPDATE ... FROM`: one same-kind aliased source table can replace one or more
target documents from the pinned snapshot when a literal revision and either a
literal source id with a target-id list (capped at 1,000), or an identity join
paired with a target-id list, are present. Arbitrary joins, cross-kind sources,
and arbitrary assignments remain outside the contract. Evidence:
`docs/qualification/track2-native-dml-update-from-2026-11-03.md`.
The same source predicate also qualifies bounded `DELETE ... USING`, with
source owner validation before target revision/CAS deletes and the same
1,000-target cap; arbitrary `USING` joins remain outside the contract.
The bounded `UPDATE ... FROM` assignment may also use the direct typed source
form `CAST(source.document_json AS JSON)`, reusing the same owner-checked
revision/CAS path; arbitrary JSON expressions and non-direct casts remain
rejected. Evidence:
`docs/qualification/track2-native-dml-update-from-2026-11-03.md`.
Batch validation is fail-closed: if any target is missing or invalid, the
pre-batch staged view is restored and no earlier list member can be published
by a later `COMMIT`.
| Metadata protocol | Qualified (bounded) | SHOW SESSION, SHOW FUNCTIONS, catalog/schema/table metadata, EXPLAIN, response paging, cancellation links, and session update headers. The current AKS image passes an authenticated Trino-wire sweep for these controls with exact rows and drained pages. Prepared `DESCRIBE OUTPUT` now infers `json` for `JSON_PARSE` and `bigint` for `CARDINALITY`, with focused evidence in `docs/qualification/track2-trino-prepared-output-json-metadata-2026-10-18.md`. Scalar arithmetic, predicates, string concatenation, and `EXTRACT` also return their bounded output types (`docs/qualification/track2-trino-prepared-output-scalar-metadata-2026-10-18.md`). Literal `ARRAY[...]`, `MAP(ARRAY[...], ARRAY[...])`, and `ROW(...)` signatures are reported as `array(...)`, `map(...)`, and `row(...)` (`docs/qualification/track2-trino-prepared-output-complex-metadata-2026-10-18.md`, `docs/qualification/track2-trino-prepared-output-row-metadata-2026-10-18.md`). Direct `fieldN` selection from a literal ROW propagates the selected field type (`docs/qualification/track2-trino-prepared-output-row-field-metadata-2026-10-18.md`), and the prepared route returns that complex signature over HTTP (`docs/qualification/track2-trino-prepared-output-complex-wire-metadata-2026-10-18.md`). Typed NULL MAP casts now preserve `map(varchar,bigint)` in prepared output metadata, with focused evidence in `docs/qualification/track2-trino-prepared-output-typed-null-map-metadata-2026-10-18.md`. Trino response shaping now validates native `next_uri` links and emits only relative `/v1/trino/query/<id>/results/<page>` links, rejecting unrelated routes, malformed/non-numeric pages, query strings, fragments, and non-string values (`docs/qualification/track2-trino-next-uri-guard-2026-10-18.md`). | Broader external-client compatibility and release-corpus coverage. |
The bounded product `MERGE` contract now also qualifies SQL Server's `WHEN NOT MATCHED BY SOURCE THEN DELETE` after matched-update and not-matched-insert clauses. Source ids are evaluated against one pinned snapshot, owned target rows absent from that set become revision-CAS deletes, and the expanded affected-row set remains capped at 1,000. Exact parser and transaction evidence is recorded in `docs/qualification/track2-native-dml-merge-2026-10-28.md`.
Matched-only `MERGE` clauses also accept the bounded source predicates
`source.id = 'literal'` and `source.id IN ('literal', ...)`; excluded source
rows are no-ops and selected rows retain ownership and revision/CAS checks.
The equivalent bounded target predicates `target.id = 'literal'` and
`target.id IN ('literal', ...)` are also accepted when the target alias is
declared; the `ON target.id = source.id` equality makes them deterministic
filters over the same source batch. General search conditions, other
target-column predicates, `NOT IN`, and multi-clause predicate combinations
remain outside the contract. Evidence:
`docs/qualification/track2-native-dml-merge-predicates-2026-11-03.md`.

Insert-only `WHEN NOT MATCHED` clauses also accept the bounded source-only
forms `source.id = 'literal'` and `source.id IN ('literal', ...)`. Kaveon
filters the source batch before staging idempotent create-if-absent commands;
`target.id` is rejected because no target row exists in that clause. The
transaction API idempotence test and parser coverage are recorded in the same
qualification note.

Bounded `MERGE` matched updates and not-matched inserts also accept the direct
typed source assignment `CAST(source.document_json AS JSON)`. The insert
document may also be a bounded literal or `CAST('<json>' AS JSON)`. Matched updates
and `WHEN NOT MATCHED BY SOURCE THEN UPDATE` may also use a bounded literal
`CAST('<json>' AS JSON)`. These are syntax-only and reuse the same
owner-checked revision/CAS path; arbitrary JSON expressions and non-direct
casts remain rejected. Evidence:
`docs/qualification/track2-native-dml-merge-json-typed-source-2026-11-03.md`.
| Explicit unsupported behavior | Qualified | Unsupported syntax fails closed with actionable SQL error names and no silent coordinator fallback; `TRY` now lowers JSON parse/format/array-get failures to NULL. Reusing a `SELECT` alias -- later in the same list or in `WHERE` -- is refused at planning, naming the alias and a rewrite, where it previously survived planning and surfaced from storage as a missing Parquet column (`docs/qualification/track2-select-alias-refusal-2026-10-23.md`). Only bare identifiers count, so a qualified column sharing an alias's name still resolves as that column. | Keep rejection corpus in every release gate. |

## Qualification commands

The bounded product-table `INSERT ... SELECT` path now also qualifies
`RETURNING id, revision, document_json` with or without a literal
`id IN (...)` list; the unfiltered form is capped at 1,000 source rows.
General lake-table DML remains outside the contract; evidence is recorded in
`docs/qualification/track2-native-dml-insert-select-source-2026-10-28.md` and
the owner-isolation regression is recorded in
`docs/qualification/track2-native-dml-source-owner-isolation-2026-10-29.md`.

This note supersedes the older Native DML matrix wording that listed all
source-copy document projections as open; the bounded filtered and unfiltered
forms are qualified.

Product-record `RETURNING *` is now qualified as the explicit stable
`id`/`revision`/`document_json` projection. The same projection is exercised
for bounded typed-row conflict-upsert and delete; it does not widen the
contract to arbitrary lake-table schemas. Evidence is recorded in
`docs/qualification/track2-native-dml-returning-document-2026-10-29.md`.

The T-SQL row above is backed by the versioned 201-case corpus in
`engine/qualification/fixtures/tsql-read-compatibility-corpus-2026-10-28.json`;
the distributed evidence is recorded in the linked qualification documents.
The latest ten cases are bounded `ASCII`, `UNICODE`, `CHAR`, `NCHAR`,
`NULLIF` (with exact local/three-worker evidence in
`docs/qualification/track2-tsql-nullif-2026-11-03.md`), `ROUND` operation mode, and the value-only/ordinal/row-local-lateral/
`CROSS APPLY` `STRING_SPLIT` forms, with
locale-independent UTF-8/byte semantics and the row-producing qualification
documented in
`docs/qualification/track2-tsql-character-code-2026-10-29.md`. This note
supersedes the older case-count wording embedded in the capability table.
The bounded SQL Server `PARSENAME` slice is also covered by focused
three-worker differentials for plain, bracketed, and quoted dotted names,
including out-of-range parts
and malformed segments. This remains local distributed evidence only; deployed
and external-client parity are not claimed. Evidence:
`docs/qualification/track2-tsql-parsename-2026-11-03.md`.
Literal `CONVERT`/`TRY_CONVERT` timestamp styles are likewise covered by a
focused three-worker differential for ISO and date-only styles; the prior
planner-only boundary is closed for that literal shape. Evidence:
`docs/qualification/track2-tsql-convert-timestamp-literals-2026-10-29.md`.
The two newest cases qualify SQL Server/ClickHouse-compatible
`GROUP BY ... WITH ROLLUP` and `WITH CUBE` modifier spellings by comparing
three-worker results with the existing explicit grouping-set forms; `WITH
TOTALS` and mixed modifier forms remain explicit rejections. Evidence:
`docs/qualification/track2-tsql-group-by-modifiers-2026-11-02.md`.
The capability row's historical corpus pointer is superseded by the 201-case
corpus and pin above; do not use its older count as current evidence.
The two newest cases also qualify native SQL Server/Fabric `JSON_VALUE` and
`JSON_QUERY` text forms: scalar extraction returns text (or NULL for a
container), while `JSON_QUERY` returns canonical container text. Exact local
and three-worker evidence is retained in
`docs/qualification/track2-tsql-json-text-functions-2026-11-02.md`.
The bounded `PERCENTILE_CONT` and `PERCENTILE_DISC` window forms are also
qualified for one literal fraction, one numeric `WITHIN GROUP` key, and
partition-wide interpolation or discrete selection; ambiguous dynamic/order
shapes remain explicit rejections. Evidence is in
`docs/qualification/track2-tsql-percentile-cont-2026-11-02.md`.

Run from `engine/`:

```powershell
cargo test --workspace --no-fail-fast --quiet
cargo test -p kaveon-server trino_ --quiet
cargo test -p kaveon-server --bin kaveon-server differential_tests --quiet
```

Run from the repository root:

```powershell
node scripts/validate-docs.mjs
```

A parity claim requires the exact-result reference, workload inputs, image or
commit digest, latency/resource measurements, and failure count to be retained
under `docs/qualification/`. Passing focused tests alone does not qualify a
three-worker, cloud, or broad federated claim.


<!-- Correlated lateral ordered LIMIT evidence: docs/qualification/distributed-correlated-lateral-ordered-limit-2026-10-18.md -->
