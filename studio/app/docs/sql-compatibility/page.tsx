import { Callout, PageHeader, Pager } from "../../../components/docs/prose";

export const metadata = { title: "Engine SQL Compatibility" };

export default function SqlCompatibilityDocs() {
  return <div className="docs-prose">
    <PageHeader
      eyebrow="Engine"
      title="SQL compatibility"
      lead="A practical guide to the SQL Kaveon Engine can execute, the boundaries it enforces, and the behavior users can rely on."
    />

    <Callout type="note">
      The Engine supports the documented analytical SQL surface. Availability is bounded by the syntax, types,
      and execution behavior listed here; deployment-specific scale and reliability guarantees require separate
      release qualification.
    </Callout>

    <h2>Available SQL scope</h2>
    <table><thead><tr><th>Capability</th><th>Available scope</th><th>Qualification boundary</th></tr></thead><tbody>
      <tr><td>Read queries</td><td><code>SELECT</code>, projection, aliases, filters, grouping, <code>HAVING</code>, ordering, null placement, limits, offsets, and bounded fetch forms.</td><td>Local and distributed execution cases; semantics are bounded by supported types and operators.</td></tr>
      <tr><td>Aggregates</td><td>Standard aggregates, exact distinct aggregates, aggregate filters, and approximate statistics functions.</td><td>Local and multi-worker merge cases. Approximate results expose their estimate/error contract.</td></tr>
      <tr><td>Joins</td><td>Inner, outer, cross, semi, and anti joins. Equality joins use hash repartition or a bounded broadcast plan; selected residual and correlated forms are supported.</td><td>Representative distributed correctness cases pass. Skew, high cardinality, and sustained-load qualification remain separate.</td></tr>
      <tr><td>Subqueries and CTEs</td><td>Derived tables, non-recursive CTEs, selected scalar and membership subqueries, and a bounded linear integer recursive CTE.</td><td>Only documented decorrelated forms are available. General recursive graphs and arbitrary correlation are not.</td></tr>
      <tr><td>Windows</td><td>Ranking, value, and aggregate windows, supported frames, and <code>QUALIFY</code>.</td><td>Exact local and multi-worker cases cover documented shapes. Some mixed-key and fully parallel combinations remain unqualified.</td></tr>
      <tr><td>Set operations</td><td><code>UNION</code>, <code>INTERSECT</code>, and <code>EXCEPT</code>, including supported <code>ALL</code> semantics.</td><td>Local semantics and representative distributed multiplicity cases.</td></tr>
      <tr><td>Expressions</td><td>Conditional, comparison, numeric, text, date/time, array, map, row, and JSON functions within documented type combinations.</td><td>Function-level tests and the finite end-to-end corpus; uncommon coercions and error edges remain open.</td></tr>
      <tr><td>Plans and metadata</td><td><code>EXPLAIN</code>, <code>EXPLAIN ANALYZE</code>, supported catalog DDL, table description, and metadata discovery.</td><td>Plan-only and measured-execution behavior are tested separately; catalog metadata remains coordinator-local.</td></tr>
      <tr><td>Table maintenance</td><td><code>ANALYZE</code>, <code>SHOW STATS</code>, and admin-only <code>OPTIMIZE</code> for Parquet compaction and layout rewrites.</td><td><code>OPTIMIZE</code> selects and rewrites whole Parquet files; it does not rewrite Delta or Iceberg tables.</td></tr>
    </tbody></table>

    <h2>SQL that is outside this surface</h2>
    <ul>
      <li>General lake-table DML (<code>INSERT</code>, <code>UPDATE</code>, <code>DELETE</code>, <code>MERGE</code>); the supported Parquet <code>OPTIMIZE</code> command is a bounded exception. Product-record transactions use the KaveonDB API.</li>
      <li>General recursive query graphs, arbitrary correlated subqueries, unrestricted <code>APPLY</code>, and table-valued functions.</li>
      <li>Every possible type coercion, complex-type function combination, window partition strategy, and date/time edge case.</li>
    </ul>
    <p>Unsupported forms fail explicitly. Use the topic index below to open the detailed reference at the relevant section.</p>

    <h2>Detailed reference by topic</h2>
    <table><thead><tr><th>Topic</th><th>What it covers</th></tr></thead><tbody>
      <tr><td><a href="https://github.com/PruthviProdduturi/Kaveon/blob/dev/docs/reference/engine-sql-compatibility.md#current-engine-support">Engine SQL and query forms</a></td><td>Statements, operators, types, NULL behavior, errors, and bounded syntax.</td></tr>
      <tr><td><a href="https://github.com/PruthviProdduturi/Kaveon/blob/dev/docs/reference/engine-sql-compatibility.md#approximate-aggregates">Statistics and approximate aggregates</a></td><td>Sketch-backed estimates, accuracy contracts, and when the Engine can answer from stored statistics.</td></tr>
      <tr><td><a href="https://github.com/PruthviProdduturi/Kaveon/blob/dev/docs/reference/engine-sql-compatibility.md#bounded-compatibility-aliases">SQL Server and Fabric compatibility</a></td><td>Supported aliases, T-SQL-shaped syntax, bounded lowerings, and explicit exclusions.</td></tr>
      <tr><td><a href="https://github.com/PruthviProdduturi/Kaveon/blob/dev/docs/reference/engine-sql-compatibility.md#transaction-api-boundary">KaveonDB transactions</a></td><td>The separate, bounded product-record transaction surface; it is not Engine lake-table DML.</td></tr>
      <tr><td><a href="https://github.com/PruthviProdduturi/Kaveon/blob/dev/docs/reference/engine-sql-compatibility.md#cli-metadata-surface">CLI and catalog metadata</a></td><td>Metadata statements and identity-aware catalog visibility, with install and command guidance in the <a href="/docs/cli">CLI manual</a>.</td></tr>
      <tr><td><a href="https://github.com/PruthviProdduturi/Kaveon/blob/dev/docs/reference/engine-sql-compatibility.md#current-execution-semantics">Execution behavior</a></td><td>Distributed planning, cancellation, result caching, history retention, and result delivery.</td></tr>
    </tbody></table>
    <p>The <a href="https://github.com/PruthviProdduturi/Kaveon/blob/dev/docs/reference/engine-sql-compatibility.md">full compatibility inventory</a> is maintained with the source so exact implementation boundaries can be reviewed.</p>

    <h2>How to read the compatibility reference</h2>
    <p>“Available · bounded” means the listed SQL form has a defined implementation boundary. It does not imply
      that every combination has identical behavior across every type, format, deployment, or worker topology.
      The detailed reference lists those constraints. Release qualification records are maintained separately.</p>

    <Callout type="warn">
      Do not infer support from a parser accepting a statement. A claim requires compatible parsing, binding,
      planning, physical execution, result semantics, and the stated qualification boundary.
    </Callout>
    <Pager prev={{ href: "/docs/engine/sql", title: "SQL and execution" }} next={{ href: "/docs/engine/optimizer", title: "Query optimization" }} />
  </div>;
}
