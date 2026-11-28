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
    <table>
      <thead><tr><th>Area</th><th>Available scope</th></tr></thead>
      <tbody>
        <tr><td>Read queries</td><td><code>SELECT</code>, strict column projection, aliases, filters, grouping, <code>HAVING</code>, ordering, null placement, <code>LIMIT</code>, <code>OFFSET</code>, and bounded <code>FETCH</code> forms.</td></tr>
        <tr><td>Aggregates</td><td><code>COUNT</code>, <code>SUM</code>, <code>AVG</code>, <code>MIN</code>, <code>MAX</code>, exact distinct aggregates, aggregate filters, and documented approximate statistics functions.</td></tr>
        <tr><td>Joins</td><td>Inner, left, right, full, cross, semi, and anti joins. Equality-key joins can repartition or broadcast; bounded residual and correlated forms have narrower rules.</td></tr>
        <tr><td>Nested queries</td><td>CTEs, derived tables, uncorrelated scalar subqueries, and selected decorrelated scalar, membership, and existence forms. A bounded linear integer recursive CTE is supported; general recursive graphs are not.</td></tr>
        <tr><td>Windows and sets</td><td>Ranking, value, and aggregate windows with supported frames; <code>QUALIFY</code>; <code>UNION</code>, <code>INTERSECT</code>, and <code>EXCEPT</code> including documented multiplicity forms.</td></tr>
        <tr><td>Expressions and types</td><td>Conditional, comparison, numeric, string, date/time, array, map, row, and JSON expressions for the types and combinations listed in the compatibility reference.</td></tr>
        <tr><td>Plans and metadata</td><td><code>EXPLAIN</code>, measured <code>EXPLAIN ANALYZE</code>, catalog DDL, <code>DESCRIBE</code>, and metadata discovery through the supported Engine interfaces.</td></tr>
      </tbody>
    </table>
    <p>Each entry has a finite semantic boundary. For exact functions, types, null behavior, and rejected forms, see the <a href="/docs/sql-compatibility">SQL compatibility reference</a>.</p>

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
      <li>General table-changing SQL such as <code>INSERT</code>, <code>UPDATE</code>, <code>DELETE</code>, and <code>MERGE</code> is not part of the analytical SQL surface. Product-record writes use KaveonDB&apos;s transaction API.</li>
      <li>General recursive CTE graphs, arbitrary correlated subqueries, table-valued functions, and unrestricted <code>APPLY</code> remain unsupported; only listed bounded forms execute.</li>
      <li>Non-equality predicates can be evaluated for supported inner joins, but outer-join residual predicates have narrower binding rules. See the compatibility reference before relying on a complex <code>ON</code> clause.</li>
      <li>Some mixed-key and parallel window shapes, complex-type combinations, decimal edges, and date/time edge cases remain outside the qualified surface.</li>
    </ul>
    <Callout type="warn">
      A documented statement form does not imply every type combination or workload is supported. Unsupported syntax is rejected
      rather than treated as available because it parses.
    </Callout>

    <Pager prev={{ href: "/docs/engine/architecture", title: "Engine Architecture" }} next={{ href: "/docs/engine/distributed", title: "Distributed Runtime" }} />
  </div>;
}
