import { Callout, Code, PageHeader, Pager } from "../../../../components/docs/prose";

export const metadata = { title: "Statistics and precomputed answers" };

export default function EngineStatisticsDocs() {
  return <div className="docs-prose">
    <PageHeader
      eyebrow="Engine"
      title="Statistics and precomputed answers"
      lead="Engine records source-versioned table facts and sketches. The optimizer uses them to estimate work; a narrow set of matching queries can return from current statistics or a compatible precomputed cube without scanning the lake."
    />

    <Callout type="note">
      An answer from statistics is exact only when the required recorded value is exact and the statistics match the source snapshot pinned by the query. Sketch-based answers are estimates and are labeled as such in the query record.
    </Callout>

    <h2>Build statistics with ANALYZE</h2>
    <p><code>ANALYZE</code> records table and column statistics against the identity of the source it inspected. A later source version cannot silently reuse an old answer.</p>
    <Code lang="sql">{`-- Metadata and supported file-footer facts; no table data pages
ANALYZE lake.analytics.events;

-- Full scan to collect per-column HLL and KLL sketches
ANALYZE lake.analytics.events WITH (sketches = true);

-- Exact distinct counts for all columns, or selected columns
ANALYZE lake.analytics.events WITH (distinct = true);
ANALYZE lake.analytics.events WITH (columns = ARRAY['user_id', 'country']);

-- Build bounded grouped summaries for the table's declared shape
ANALYZE lake.analytics.events WITH (cube = true);`}</Code>
    <ul>
      <li>The default form reads supported metadata and file footers; it does not scan data pages.</li>
      <li><code>sketches = true</code> reads the table to build HyperLogLog distinct estimates, KLL quantile sketches, and supported numeric summaries. When the distributed scan path is available, workers perform the read; otherwise the Engine uses its coordinator path.</li>
      <li><code>distinct = true</code> records exact distinct counts for all columns. <code>columns = ARRAY[…]</code> selects columns. Exact distinct counts require reading the selected values.</li>
      <li><code>cube = true</code> builds bounded grouped summaries for the table&apos;s declared shape. It is not an arbitrary materialized view; only query shapes compatible with that cube can use it.</li>
    </ul>
    <p>For the full statistics schema, refresh behavior, supported cube shape, resource use, and SQL details, see the <a href="https://github.com/PruthviProdduturi/Kaveon/blob/dev/docs/engine/statistics-and-precomputed-answers.md">statistics reference</a> and <a href="/docs/engine/configuration">Engine settings</a>.</p>

    <h2>What can avoid a table scan?</h2>
    <table>
      <thead><tr><th>Query form</th><th>Condition</th><th>Answer type</th></tr></thead>
      <tbody>
        <tr><td><code>COUNT(*)</code></td><td>Current statistics include the exact row count.</td><td>Exact.</td></tr>
        <tr><td><code>MIN(col)</code> / <code>MAX(col)</code></td><td>Current statistics include a known null count and exact bounds for the column.</td><td>Exact; empty or all-null input returns NULL.</td></tr>
        <tr><td><code>COUNT(DISTINCT col)</code></td><td>An exact distinct count for that column was recorded at the pinned source version.</td><td>Exact. Otherwise it scans.</td></tr>
        <tr><td><code>APPROX_COUNT_DISTINCT(col)</code></td><td>A current distinct sketch or exact distinct count is available.</td><td>Estimate from HyperLogLog, or exact when the recorded exact count is used.</td></tr>
        <tr><td><code>APPROX_PERCENTILE(col, p)</code></td><td>A current quantile sketch is available.</td><td>KLL estimate with its rank-error information.</td></tr>
        <tr><td>Supported grouped query</td><td>A current cube contains the requested dimensions and measures, and the query matches the supported cube shape.</td><td>Exact or approximate according to the stored measure; unmatched shapes scan.</td></tr>
      </tbody>
    </table>
    <p>Statistics-only answers are deliberately narrow: no arbitrary filter, join, grouping, HAVING, or projection can be inferred from a table-wide row count or sketch. A grouped or filtered approximate aggregate computes from the qualifying rows unless a compatible cube answers it.</p>

    <h2>Statistics also guide plans</h2>
    <p>When a query cannot be answered from a stored summary, current table and column statistics can still estimate filtered row counts and bytes. The optimizer uses those estimates for supported choices such as join build side and broadcast eligibility. Unsupported predicates receive conservative estimates rather than a fabricated precise count.</p>

    <h2>Freshness and exactness</h2>
    <ol>
      <li>The Engine identifies the source snapshot for the query and the source version described by the statistics.</li>
      <li>It answers from statistics only when the source identity matches and the required statistic is present.</li>
      <li>If statistics are stale, incomplete, or lack exact bounds/counts, the query follows its computed path.</li>
      <li>The query record identifies a statistics or cube answer with <code>execution.mode = &quot;context&quot;</code>; a computed scan records its execution path and scan metrics.</li>
    </ol>
    <p>To measure scan performance, control both statistics answers and result caching for the comparison. <code>use_statistics = false</code> bypasses the supported statistics-answer path; <code>result_cache = false</code> prevents a prior result from hiding execution work. These settings do not make unlike source versions or cache states comparable.</p>

    <Callout type="warn">
      HLL and KLL results are estimates, not exact cardinalities or quantiles. Filtered and grouped approximate queries cannot reuse a table-wide sketch unless a compatible cube provides the requested result. Statistics improve plans only when their source identity is current; stale statistics never answer a query.
    </Callout>
    <p>See <a href="/docs/engine/optimizer">Query optimization</a> for plan choices, <a href="/docs/engine/storage">Storage and catalogs</a> for source snapshots, and <a href="/docs/engine/qualification">Qualification</a> for evidence scope.</p>
    <Pager prev={{ href: "/docs/engine/optimizer", title: "Query optimization" }} next={{ href: "/docs/engine/distributed", title: "Distributed runtime" }} />
  </div>;
}
