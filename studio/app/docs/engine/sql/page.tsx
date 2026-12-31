import { Callout, Code, PageHeader, Pager } from "../../../../components/docs/prose";

export const metadata = { title: "Engine SQL" };

export default function EngineSqlDocs() {
  return <div className="docs-prose">
    <PageHeader
      eyebrow="Engine"
      title="SQL and execution"
      lead="Kaveon Engine runs a bounded, explicitly documented SQL surface. Support means the statement can be planned and executed; parser acceptance alone is not enough."
    />

    <Callout type="note">
      This page describes SQL executed by Kaveon Engine over registered lake tables. A statement routed to an
      external database follows that database&apos;s own SQL behavior. Catalog commands manage Engine metadata and
      do not imply general table DML.
    </Callout>

    <h2>Available query shapes</h2>
    <div className="engine-table-scroll"><table className="engine-scope-table">
      <thead><tr><th>Area</th><th>Available scope</th></tr></thead>
      <tbody>
        <tr><td><strong>Read queries</strong></td><td><code>SELECT</code>, strict column projection, aliases, filters, grouping, <code>HAVING</code>, ordering, null placement, <code>LIMIT</code>, <code>OFFSET</code>, and bounded <code>FETCH</code> forms.</td></tr>
        <tr><td><strong>Aggregates</strong></td><td><code>COUNT</code>, <code>SUM</code>, <code>AVG</code>, <code>MIN</code>, <code>MAX</code>, exact distinct aggregates, aggregate filters, and documented approximate statistics functions.</td></tr>
        <tr><td><strong>Joins</strong></td><td>Inner, left, right, full, cross, semi, and anti joins. Equality-key joins can repartition or broadcast; bounded residual and correlated forms have narrower rules.</td></tr>
        <tr><td><strong>Nested queries</strong></td><td>CTEs, derived tables, uncorrelated scalar subqueries, and selected decorrelated scalar, membership, and existence forms. A bounded linear integer recursive CTE is supported; general recursive graphs are not.</td></tr>
        <tr><td><strong>Windows and sets</strong></td><td>Ranking, value, and aggregate windows with supported frames; <code>QUALIFY</code>; <code>UNION</code>, <code>INTERSECT</code>, and <code>EXCEPT</code> including documented multiplicity forms.</td></tr>
        <tr><td><strong>Expressions and types</strong></td><td>Conditional, comparison, numeric, string, date/time, array, map, row, and JSON expressions for the types and combinations listed in the compatibility reference.</td></tr>
        <tr><td><strong>Plans and metadata</strong></td><td><code>EXPLAIN</code>, measured <code>EXPLAIN ANALYZE</code>, <code>ANALYZE</code>, <code>SHOW STATS</code>, <code>DESCRIBE</code>, catalog DDL, and metadata discovery through supported Engine interfaces.</td></tr>
        <tr><td><strong>Parquet maintenance</strong></td><td>Admin-only <code>OPTIMIZE</code> compacts and rewrites selected Parquet files using their registered layout. Delta and Iceberg rewrites are rejected; their transaction logs are not written by the Engine.</td></tr>
      </tbody>
    </table></div>
    <p>Search the <a href="/docs/engine/functions">SQL function reference</a> for argument types and examples. For supported statements and limits, see the <a href="/docs/engine/sql-compatibility">SQL compatibility reference</a>.</p>

    <h2>Example</h2>
    <Code lang="sql">{`SELECT region,
       count(*) AS orders,
       sum(total) AS revenue,
       row_number() OVER (ORDER BY sum(total) DESC) AS rank
FROM warehouse.sales.orders
WHERE ordered >= DATE '2026-01-01'
GROUP BY region
HAVING sum(total) > 1000
ORDER BY revenue DESC NULLS LAST
LIMIT 20;`}</Code>

    <h2>Distributed execution</h2>
    <p>
      The planner turns supported query shapes into stages. Workers scan and process Arrow batches; partial
      aggregate states, join inputs, and sorted partitions move through bounded exchanges. Shapes without a
      distributed plan run on the coordinator or fail explicitly when they cannot satisfy a safety boundary.
      The plan and query record identify the selected execution path.
    </p>

    <h2>Explicit boundaries</h2>
    <ul>
      <li>General lake-table DML such as <code>INSERT</code>, <code>UPDATE</code>, <code>DELETE</code>, and <code>MERGE</code> is not part of the analytical SQL surface. <code>OPTIMIZE</code> is the bounded Parquet-maintenance exception; it does not mutate Delta or Iceberg tables. Product-record writes use KaveonDB&apos;s transaction API.</li>
      <li>Use <code>TABLE(sequence(...))</code> for integer ranges. General recursive CTE graphs, arbitrary correlated subqueries and unrestricted <code>APPLY</code> remain unsupported.</li>
      <li>Non-equality predicates can be evaluated for supported inner joins, but outer-join residual predicates have narrower binding rules. See the compatibility reference before relying on a complex <code>ON</code> clause.</li>
      <li>Some mixed-key and parallel window shapes, complex-type combinations, decimal edges, and date/time edge cases remain outside the qualified surface.</li>
    </ul>
    <Callout type="warn">
      A documented statement form does not imply every type combination or workload is supported. Unsupported syntax is rejected
      rather than treated as available because it parses.
    </Callout>

    <Pager prev={{ href: "/docs/engine/architecture", title: "Architecture" }} next={{ href: "/docs/engine/functions", title: "SQL function reference" }} />
  </div>;
}
