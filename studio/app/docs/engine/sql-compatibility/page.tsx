import { Callout, PageHeader, Pager } from "../../../../components/docs/prose";

export const metadata = { title: "SQL compatibility" };

const groups = [
  ["Query language", "SELECT, projection, predicates, grouping, HAVING, ordering, NULL placement, LIMIT/OFFSET/FETCH, CTEs, derived tables, bounded recursive integer sequences, set operations, and supported window forms."],
  ["Relational operators", "Inner, outer, cross, semi, and anti joins; equality joins can use local or distributed hash plans, with bounded residual, correlated, and broadcast forms."],
  ["Types and expressions", "Typed numeric, string, boolean, date/time, array, map, row, and JSON values with explicit coercion, NULL, overflow, and result-serialization boundaries."],
  ["Aggregates and statistics", "Exact COUNT/SUM/AVG/MIN/MAX and DISTINCT paths; bounded approximate distinct and percentile functions; ANALYZE and statistics-backed answers when the source identity and stored sketches qualify."],
  ["Planning and metadata", "EXPLAIN plan forms, executing EXPLAIN ANALYZE, ANALYZE, SHOW STATS, catalog DDL, metadata discovery, and prepared statements within the documented permissions and result contracts."],
  ["Selected T-SQL syntax", "TOP, WITH TIES, selected date and time functions, conversions, DATEFIRST settings and bit operations. See the function reference for supported inputs and return types."],
  ["KaveonDB transactional statements", "A separate, bounded product-record transaction API and SQL surface. Its INSERT/UPDATE/DELETE/MERGE support does not imply lake-table DML in the analytical Engine."],
];

export default function EngineSqlCompatibilityDocs() {
  return <div className="docs-prose">
    <PageHeader
      eyebrow="Kaveon Engine"
      title="SQL compatibility"
      lead="The Engine supports a growing, explicitly bounded SQL surface. Compatibility is defined by executed semantics and client-visible results—not by whether a statement parses."
    />

    <Callout type="note"><strong>Read this as a contract by shape.</strong> A listed statement or function is available only for the combinations documented in the reference. Types, coercions, NULL behavior, errors, distributed plans, and client serialization can each narrow that boundary.</Callout>

    <h2>Compatibility areas</h2>
    <div className="engine-table-scroll"><table><thead><tr><th>Area</th><th>Documented scope</th></tr></thead><tbody>
      {groups.map(([name, scope]) => <tr key={name}><th scope="row">{name}</th><td>{scope}</td></tr>)}
    </tbody></table></div>

    <h2 id="tsql">T-SQL read queries</h2>
    <p>Use <code>TOP</code> to limit rows or <code>TOP PERCENT</code> to take a share of the result. Add a unique tie-breaker to <code>ORDER BY</code> for a repeatable cut. To include every row tied at the boundary, use <code>WITH TIES</code> and order by the values that define a tie. Use <code>TRY_CONVERT</code> for supported conversions where invalid input should return NULL.</p>
    <p>See <a href="/docs/engine/functions#bit-fields">bit operations</a> and <a href="/docs/engine/functions#statement-clock">statement time</a> for examples and differences in result types. General correlated <code>APPLY</code>, <code>PIVOT</code> and <code>UNPIVOT</code> remain outside this scope.</p>

    <h2>Compatibility means more than a successful query</h2>
    <p>For a query to count as compatible, compare the ordered result values, column names, logical and wire types, NULL behavior, and expected failure identity. A planner may accept syntax whose physical execution is not available; such a shape is not supported. A passing differential case covers only its specific inputs, data types, client protocol, and reference version.</p>
    <ul>
      <li><strong>Exact behavior:</strong> values and types match the declared reference semantics, including duplicate and NULL behavior.</li>
      <li><strong>Approximate behavior:</strong> the function names its error model and tolerance; approximate output is not an exact compatibility result.</li>
      <li><strong>Bounded behavior:</strong> limits such as recursive depth, supported coercions, or table-mutation forms are stated and rejected outside their boundary.</li>
      <li><strong>Distributed behavior:</strong> local correctness does not establish worker execution. The physical plan and distributed differential evidence must cover that path separately.</li>
    </ul>

    <h2>Find the precise boundary</h2>
    <p>The <a href="https://github.com/PruthviProdduturi/Kaveon/blob/dev/docs/reference/engine-sql-compatibility.md">full SQL and function compatibility inventory</a> lists supported forms, type combinations, result semantics, and explicit exclusions. It also separates analytical lake-table SQL from KaveonDB product-record transactions. Use that inventory before depending on a function or edge case.</p>
    <p>For reproducible comparison procedure and the evidence a pass establishes, see <a href="/docs/engine/qualification">Qualification boundaries</a>. For current implementation and roadmap status, see <a href="/docs/engine/capabilities">Engine capabilities</a>.</p>
    <Callout type="warn">Kaveon Engine does not claim complete Trino, SQL Server, or Fabric Warehouse SQL compatibility. Compatibility advances through named cases and versioned evidence; unlisted combinations remain unsupported or unqualified.</Callout>

    <Pager prev={{ href: "/docs/engine/functions", title: "SQL function reference" }} next={{ href: "/docs/engine/optimizer", title: "Query optimization" }} />
  </div>;
}
