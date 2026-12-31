import { Code, PageHeader, Pager } from "../../../../components/docs/prose";
import FunctionIndex from "./FunctionIndex";

export const metadata = { title: "SQL function reference" };

export default function FunctionsPage() {
  return <div className="docs-prose">
    <PageHeader eyebrow="Engine" title="SQL function reference"
      lead="Find a function, compare argument types and copy an example into SQL Lab. The examples use literals or inline rows so you can run them without a dataset." />
    <h2 id="lookup">Function index</h2>
    <p>Expand a name to see its type signatures and example queries. The type after the arrow is the result. Letters such as <code>T</code> stand for input types. For special syntax such as <code>LISTAGG</code>, use the SQL example to write the call. The index covers the examples shown. Other argument combinations may have different limits.</p>
    <FunctionIndex />
    <h2 id="listagg">Combine values in a stable order</h2>
    <Code lang="sql">{`SELECT listagg(v, '|' ON OVERFLOW TRUNCATE '...' WITH COUNT)
       WITHIN GROUP (ORDER BY n DESC, v)
FROM (VALUES ('b',2), ('a',2), ('z',1), (NULL,3)) AS t(v,n)`}</Code>
    <p>The result is <code>a|b|z</code>. The second key breaks ties. NULL values are skipped. A group with no non-NULL values returns NULL.</p>
    <p>The default is an error if the result exceeds 1 MiB. Use <code>ON OVERFLOW TRUNCATE</code> with a marker and <code>WITH COUNT</code> to show how many values were omitted. Use <code>WITHOUT COUNT</code> for the marker alone. Truncation limits the output. The ordered aggregate still needs memory to sort the inputs.</p>
    <h2 id="sequence">Generate rows or an array</h2>
    <Code lang="sql">{`SELECT sequential_number
FROM TABLE(sequence(start => 2, stop => 8, step => 3))
ORDER BY 1`}</Code>
    <p>This produces three rows with values 2, 5 and 8. The table form requires a stop value and defaults to a start of 0 and a step of 1. Supply a negative step for descending ranges. For one array value, use <code>SELECT sequence(2, 8, 3)</code>.</p>
    <h2 id="timezone">Read a time zone offset</h2>
    <Code lang="sql">{"SELECT timezone(TIME '15:04:03.123 +05:45')"}</Code>
    <p>The result is <code>+05:45</code>. This reads the offset attached to the time. To convert a zoned timestamp to another zone, see <code>at_timezone</code> in the index.</p>
    <h2 id="colors">Format terminal output</h2>
    <Code lang="sql">{`SELECT render('Ready', color('green')) AS status,
       bar(0.5e0, 6, color('#00f'), rgb(255, 0, 0)) AS progress`}</Code>
    <p><code>render</code> and <code>bar</code> return text with ANSI escape sequences. Terminals can display the colors. Other clients may show the control characters. Use plain values for chart labels.</p>
    <p><code>color</code> accepts three-digit hex such as <code>#00f</code> or the names black, red, green, yellow, blue, magenta, cyan and white. For gradients, use hex or <code>rgb</code> endpoints. Each RGB channel ranges from 0 to 255. The bar clamps the fraction to 0 through 1 and treats negative widths as zero.</p>
    <Pager prev={{ href: "/docs/engine/sql", title: "SQL and execution" }} next={{ href: "/docs/engine/sql-compatibility", title: "SQL compatibility" }} />
  </div>;
}
