import { Callout, Code, PageHeader, Pager } from "../../../../components/docs/prose";

export const metadata = { title: "Query optimization" };

export default function EngineOptimizerDocs() {
  return <div className="docs-prose">
    <PageHeader
      eyebrow="Kaveon Engine"
      title="Query optimization"
      lead="How Kaveon Engine reduces scan work, chooses supported join plans, and exposes enough evidence to inspect the result. Every rewrite is bounded by SQL semantics and the statistics available for the pinned source."
    />

    <Callout type="note">
      <strong>Optimization is shape-dependent.</strong> Kaveon has rule-based pushdown and pruning, source-aware
      statistics, bounded cost-based join choices, and selected exact runtime filters. It does not yet have a
      general adaptive optimizer or broad dynamic-filter coverage. A plan improvement is not a performance claim
      until matched runs measure it.
    </Callout>

    <h2>Planning sequence</h2>
    <ol>
      <li><strong>Bind.</strong> Resolve names, types, scopes, and supported correlated forms against the caller-visible catalog snapshot.</li>
      <li><strong>Rewrite safely.</strong> Push supported filters toward scans and remove columns that are not needed by the result or intervening operators.</li>
      <li><strong>Use source facts.</strong> Read row counts, bytes, and current column statistics when the source identity matches the pinned table version.</li>
      <li><strong>Choose a physical shape.</strong> Select supported local or distributed operators, join distribution, and bounded worker stages.</li>
      <li><strong>Execute and measure.</strong> Record observed stage and task details; estimates remain estimates and are not substituted for runtime measurements.</li>
    </ol>

    <h2>Implemented optimization rules</h2>
    <div className="engine-table-scroll"><table>
      <thead><tr><th>Rule</th><th>Behavior</th><th>Boundary</th></tr></thead>
      <tbody>
        <tr><td>Filter pushdown</td><td>Moves supported predicates toward scans and translates eligible expressions into storage predicates. Direct typed range filters can cross selected inner equijoins when the source key types are identical.</td><td>Unsupported expressions remain in the logical plan. Range propagation avoids outer joins, ambiguous joins, and coercions whose comparison semantics could differ.</td></tr>
        <tr><td>Projection pruning</td><td>Tracks columns required by projections, filters, grouping keys, aggregates, ordering, and joins so scans can request a narrower schema.</td><td>Operators that require all input columns retain them. Pruning does not imply every storage reader or file layout can avoid all bytes.</td></tr>
        <tr><td>File and row-group pruning</td><td>Uses partition values and available Parquet metadata to skip data that cannot satisfy supported predicates. Parquet Bloom filters can rule out row groups for supported probes.</td><td>Pruning depends on the predicate form and metadata written into the files. Missing or inconclusive metadata means the data is read.</td></tr>
        <tr><td>Statistics-based selectivity</td><td>Uses current table statistics such as row counts, null fractions, distinct counts, bounds, and quantiles for supported estimates.</td><td>Unknown predicates and stale statistics fall back conservatively. Estimates can be wrong and are not runtime observations.</td></tr>
        <tr><td>Join ordering</td><td>For eligible connected inner equijoin trees, compares bounded alternatives using source row/byte facts and available key distinct counts. The subset search is limited to four through eight plain scans in a tree-shaped join graph; narrower three-way rewrites also exist.</td><td>Outer joins, USING joins, residual/non-equality edges, derived relations, unavailable current statistics, and unsupported graph shapes do not enter the bounded reorder search. Join reordering is also skipped beneath <code>SUM</code>, <code>AVG</code>, variance, and standard-deviation aggregates because changing join order can change floating-point reduction order. Distributed partial aggregation can still change that order; bitwise stability across worker counts is not qualified.</td></tr>
        <tr><td>Common equality extraction</td><td>For a filter over a two-scan cross join, moves a qualified cross-input equality shared by every top-level OR branch into an inner-join condition; branch-specific predicates remain as a filter.</td><td>Applies only to the recognized two-scan shape when every OR branch contains the same supported equality. Other shapes and incomplete OR predicates retain their original plan.</td></tr>
        <tr><td>Build-side and distribution choice</td><td>Can broadcast a small right-side build for supported inner and left joins when the configured planner guards are met; otherwise it uses partitioned hash exchange. The current guards cap the build at 1,000,000 rows and 256 MiB, and require at least a 4:1 probe/build row ratio.</td><td>These are planner safety thresholds, not user-facing SLAs or guarantees that a broadcast will be fastest. Unknown or unsafe estimates select the conservative partitioned path.</td></tr>
        <tr><td>Exact runtime filters</td><td>Selected join plans can pass exact build-side key values to supported scan readers to avoid reading nonmatching data.</td><td>This is a bounded path, not generalized dynamic filtering across all joins, workers, formats, and storage providers.</td></tr>
        <tr><td>Result cache</td><td>Can reuse a prior result when the normalized statement, catalog snapshot, pinned source versions, and session time zone match.</td><td>This avoids recomputation; it is not a plan rewrite or a substitute for a cold-query measurement. See <a href="/docs/engine/configuration#result-cache">result cache settings</a>.</td></tr>
      </tbody>
    </table></div>

    <h2>Group counts and sums by a text key</h2>
    <p>For a single text key with <code>COUNT(*)</code> followed by <code>SUM</code>, the Engine can assign each distinct key a number within a batch. Rows update counters by number. At the batch boundary the Engine merges the counters by key, so the same label can have different numbers in different batches.</p>
    <p>This path accepts BIGINT and decimal inputs with up to 19 digits of precision. Decimal sums retain the scale and accumulate with 38 digits of precision. NULL amounts count toward the row count and contribute nothing to the sum. A group with only NULL amounts returns a NULL sum.</p>

    <p>For example, a worker can keep <code>surface</code> encoded while it computes a <a href="/docs/engine/functions#checksum">checksum</a> from a different column.</p>
    <Code lang="sql">{`SELECT surface, COUNT(*) AS n, to_hex(checksum(user_id)) AS digest
FROM events
GROUP BY surface
ORDER BY surface;`}</Code>
    <p>The scan must find a usable dictionary in every selected row group. A single projection before partial aggregation can pass the key through unchanged. If it also uses the key in another expression, such as <code>checksum(surface)</code>, the worker uses the general path for that key.</p>

    <h2>Exact counts of unique IDs</h2>
    <p>When a DISTINCT operator receives one BIGINT column, it stores a bitmap for each range of 64 IDs it encounters. Repeated IDs set the same bit. Missing ranges consume no bitmap entries, so a large gap between IDs does not require a large contiguous allocation.</p>
    <p>For <code>COUNT(DISTINCT user_id)</code>, workers can remove duplicates before exchanging the remaining keys. Matching keys must still meet on the same partition to avoid counting a user twice. The final count excludes NULL. For sparse IDs, check peak memory as well as elapsed time.</p>
    <Code lang="sql">{`SELECT surface, COUNT(DISTINCT user_id) AS distinct_users
FROM (VALUES ('Chat', 7), ('Chat', 7), ('SQL Lab', 7), ('SQL Lab', NULL))
     AS events(surface, user_id)
GROUP BY surface
ORDER BY surface`}</Code>
    <p>Both surfaces return 1. The same user counts once per surface. With one text key and one BIGINT key, the DISTINCT operator tracks the ID ranges separately for each label. It compares dictionary-encoded labels by their text because different batches can assign different codes to the same label.</p>

    <h2>Statistics and freshness</h2>
    <p><code>ANALYZE</code> stores table and column statistics against a source identity. The optimizer accepts column statistics only when they still match the identity of the pinned source; stale statistics are not used to make a current join build appear safer. Local Parquet, Delta, and Iceberg metadata can also supply exact source row and byte facts where that reader exposes them.</p>
    <p>Refresh statistics after a source changes when the table needs statistics-driven estimates. Do not run <code>ANALYZE</code> as a generic response to every slow query: first compare the plan, the source version, and the observed work.</p>

    <h2>Inspect a plan</h2>
    <Code lang="sql">{`-- Replace catalog.schema.events and its columns with your table.
-- Plan only: logical tree
EXPLAIN (TYPE LOGICAL)
SELECT region, COUNT(*) AS events
FROM catalog.schema.events
WHERE event_date >= DATE '2026-01-01'
GROUP BY region;

-- Plan only: distributed physical plan
EXPLAIN (TYPE DISTRIBUTED)
SELECT region, COUNT(*) AS events
FROM catalog.schema.events
WHERE event_date >= DATE '2026-01-01'
GROUP BY region;

-- Execute once and report observed timings and stage/task counters
EXPLAIN ANALYZE
SELECT region, COUNT(*) AS events
FROM catalog.schema.events
WHERE event_date >= DATE '2026-01-01'
GROUP BY region;`}</Code>
    <p><code>TYPE LOGICAL</code> is plan-only. <code>TYPE DISTRIBUTED</code> shows the physical/distributed plan. <code>EXPLAIN ANALYZE</code> executes the statement once and reports measured analysis, planning, execution, and stage information. It is not a dry run; use a read-only statement if execution must not mutate state.</p>

    <h2>How to validate a change</h2>
    <ol>
      <li>Keep the exact SQL, parameters, source snapshot, and statistics version.</li>
      <li>Compare logical and distributed plans; note scan columns, filters, join order, distribution, and estimated bounds.</li>
      <li>Run equivalent cold and warm cases with the result cache explicitly controlled. Repeat at the same worker count and resource limits.</li>
      <li>Compare exact results and client-visible types as well as elapsed time, rows/bytes scanned, task count, exchange, spill, and memory.</li>
      <li>Keep the rewrite only if repeated comparable runs improve the workload without changing results or exceeding resource limits.</li>
    </ol>
    <Callout type="warn">
      A single faster run does not establish an optimizer win. Cache state, object-store latency, file layout, worker
      pressure, and result delivery can all change elapsed time. Record the image digest and workload conditions
      with every performance result.
    </Callout>

    <p>See <a href="/docs/engine/sql">SQL and execution</a> for supported query forms, <a href="/docs/engine/storage">Storage and catalogs</a> for file pruning and table layout, and <a href="/docs/engine/qualification">Qualification</a> for interpreting performance and reliability claims.</p>
    <Pager prev={{ href: "/docs/engine/sql-compatibility", title: "SQL compatibility" }} next={{ href: "/docs/engine/distributed", title: "Distributed runtime" }} />
  </div>;
}
