import Link from "next/link";
import { Callout, Code, PageHeader, Pager } from "../../../../components/docs/prose";

export const metadata = {
  title: "Declared-shape aggregate cubes",
  description: "Build bounded, versioned aggregate cubes for eligible Kaveon Engine SQL queries.",
};

const limits = [
  ["Source scope", "One table, at the source version pinned by the statement."],
  ["Grouping and filter axes", "The combined group-by and dimension-predicate axes must fit a grouping stored by the cube: the total, a single axis, or an admitted pair. A query needs no more than two such axes."],
  ["Measures", "COUNT(*) and declared SUM, COUNT, MIN, or MAX measures. Distinct estimates require a declared sketch."],
  ["Filters", "Conjunctions of equality or IN predicates with non-NULL literals on declared dimensions. Ranges, disjunctions, NULL tests, and predicates on measures or time use the row path."],
  ["Fallback", "Joins, HAVING, ORDER BY, LIMIT, aggregate expressions, unsupported axes, and all other shapes execute through the regular plan."],
];

export default function EngineCubesDocs() {
  return <div className="docs-prose engine-cubes-page">
    <PageHeader
      eyebrow="Kaveon Engine · query acceleration"
      title="Declared-shape aggregate cubes"
      lead="Precompute explicitly declared, bounded groupings so eligible aggregate queries can answer from versioned cells instead of scanning the source rows."
    />

    <Callout type="note">
      This is an Engine SQL optimization, separate from the Data Language Model&apos;s compiled context. The cube stores only the groupings and measures declared for a table; it does not infer business meaning or answer arbitrary queries.
    </Callout>

    <h2>Declare the workload you want to accelerate</h2>
    <p>A shape specifies low-cardinality dimensions, measures and optional time grain. The Engine validates the declarations against the table schema and a configured cell budget. It does not silently choose dimensions from observed data.</p>
    <Code lang="sql">{`ALTER TABLE lake.sales.orders SET SHAPE (
  dimensions = ARRAY['region:20', 'status:10'],
  measures   = ARRAY['total:sum,count', 'order_id:count_distinct'],
  time       = 'order_date:day'
);

ANALYZE lake.sales.orders WITH (cube = true);`}</Code>
    <p>Dimension caps (10,000 by default) describe expected maximum cardinality and determine which combinations fit. The cube plans the grand total and single axes, then admits pairs that fit its cell budget. Measures declare the aggregates that can be materialized. Time axes support day or month grain on a timestamp; date columns support day grain. The cell budget is controlled by <Link href="/docs/engine/configuration">KAVEON_CUBE_MAX_CELLS</Link>.</p>

    <h2>Build and maintain the cube</h2>
    <ul>
      <li><strong>Build:</strong> <code>ANALYZE … WITH (cube = true)</code> reads the source and stores a cube pinned to its source version. Where a compatible worker cluster and exchange are available, the build uses distributed grouping statements; otherwise it runs on the coordinator.</li>
      <li><strong>Bound:</strong> <code>KAVEON_CUBE_MAX_CELLS</code> limits planned cube cells (default 1,000,000). A build that exceeds the bound fails; an axis that exceeds its declared cap is excluded and recorded.</li>
      <li><strong>Refresh:</strong> the statistics auto-refresh setting also governs cube refresh. Added files can be folded from per-file partials. Removals involving distinct-count sketches require a rebuild because sketches cannot subtract a file&apos;s values.</li>
      <li><strong>Invalidate:</strong> changing the shape or schema drops the prior cube. A stale or failed refresh is not used to answer a query.</li>
    </ul>

    <h2>Queries that can use cube cells</h2>
    <div className="engine-table-scroll engine-cube-table-wrap"><table className="engine-cube-table"><thead><tr><th>Query part</th><th>Eligible form</th></tr></thead><tbody>{limits.map(([part, form]) => <tr key={part}><th scope="row">{part}</th><td>{form}</td></tr>)}</tbody></table></div>
    <p>Supported aggregate names and columns must match the declaration. Exact <code>COUNT(DISTINCT)</code> is not answered from a cube; a declared HyperLogLog sketch (precision 12) supports <code>APPROX_COUNT_DISTINCT</code>, or <code>COUNT(DISTINCT)</code> when approximate mode lowers it. Approximate output is marked as approximate and includes its error information.</p>

    <h2>Know when a query used the cube</h2>
    <p>For an eligible query, the query record identifies <code>execution.mode = &quot;context&quot;</code> and the cube version in its execution detail. This path returns the stored aggregate cells without scanning source rows. If the cube is missing, stale, disabled by session settings, or cannot represent the query exactly, the optimizer uses the regular row execution path instead.</p>
    <Callout type="warn">Cube answers are exact for row counts and additive measures within the declared shape. Distinct-count answers are approximate sketches. Validate both result semantics and the selected execution mode for the workload you depend on.</Callout>

    <h2>Further reading</h2>
    <p>See <Link href="/docs/engine/optimizer">Query optimization</Link> for the planning sequence, <Link href="/docs/engine/storage">Storage and catalogs</Link> for source identity and format boundaries, and <Link href="/docs/engine/configuration">Configuration</Link> for the cell limit and refresh setting.</p>
    <Pager prev={{ href: "/docs/engine/optimizer", title: "Query optimization" }} next={{ href: "/docs/engine/distributed", title: "Distributed runtime" }} />
  </div>;
}
