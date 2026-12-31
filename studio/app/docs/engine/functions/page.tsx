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
    <h2 id="numeric-histogram">Summarize a distribution</h2>
    <p><code>numeric_histogram</code> returns a map from approximate bucket centers to total weights. Omit the weight to count each observation once.</p>
    <Code lang="sql">{`SELECT numeric_histogram(2, CAST(x AS DOUBLE), w)
FROM (VALUES (1, 3), (2, 3), (9, 4)) AS t(x, w)`}</Code>
    <p>The first two observations form a bucket centered at 1.5 with weight 6. The other bucket stays at 9 with weight 4. Rows with a NULL value or weight are skipped.</p>
    <p>Use a constant integer limit of at least two. The limit controls the number of output buckets. The aggregate retains input pairs until the final merge, so memory grows with group size. For large groups, the order in which workers deliver observations can affect bucket centers. Window calls and <code>DISTINCT</code> are unsupported.</p>
    <h2 id="sequence">Generate rows or an array</h2>
    <Code lang="sql">{`SELECT sequential_number
FROM TABLE(sequence(start => 2, stop => 8, step => 3))
ORDER BY 1`}</Code>
    <p>This produces three rows with values 2, 5 and 8. The table form requires a stop value and defaults to a start of 0 and a step of 1. Supply a negative step for descending ranges. For one array value, use <code>SELECT sequence(2, 8, 3)</code>.</p>
    <h2 id="bit-fields">Inspect and update bits</h2>
    <Code lang="sql">{`SELECT GET_BIT(4, 2) AS enabled,
       SET_BIT(7, 1, 0) AS cleared,
       LEFT_SHIFT(8, -1) AS shifted,
       BIT_COUNT(CAST(-1 AS INTEGER)) AS ones`}</Code>
    <p>The result is <code>true</code>, <code>5</code>, <code>4</code> and <code>32</code>. Bit zero is the least significant bit of the rightmost byte. For signed integers, cast the input to choose its width. Binary values retain their byte length.</p>
    <ul>
      <li><code>GET_BIT</code> returns a Boolean. <code>SET_BIT</code> sets a bit to one by default or accepts zero or one. An offset outside the input width raises an error.</li>
      <li><code>LEFT_SHIFT</code> and <code>RIGHT_SHIFT</code> fill vacated positions with zeros. A negative shift reverses direction. Shifting by the full width or more returns all zeros.</li>
      <li><code>BIT_COUNT(value)</code> counts set bits across the stored width. The existing two-argument form uses an explicit signed width.</li>
    </ul>

    <h2 id="checksum">Check whether a group changed</h2>
    <Code lang="sql">{`SELECT count(*) AS rows_seen, to_hex(checksum(x)) AS digest
FROM (VALUES (1), (2), (NULL)) AS t(x)`}</Code>
    <p>The result is 3 rows counted and <code>EA51BC7B38D908D5</code>. Changing row order leaves the checksum unchanged. Duplicate values and NULLs contribute to the sum. An empty group returns NULL.</p>
    <p>Use the same input types in both queries. Compare each group separately with <code>GROUP BY</code> or limit the input with <code>FILTER</code>. A matching checksum can hide a collision. Compare rows and schemas directly when you need exact equality.</p>

    <h2 id="surface-point">Place a label inside a polygon</h2>
    <Code lang="sql">{`SELECT ST_AsText(ST_PointOnSurface(ST_GeometryFromText(
    'POLYGON ((0 0,0 10,10 10,10 0,0 0),(2 2,2 8,8 8,8 2,2 2))'
))) AS label_point`}</Code>
    <p>The center of this square falls in a hole. <code>ST_PointOnSurface</code> returns <code>POINT (1 5)</code>, halfway across the left strip. Use it for a label that belongs inside a valid planar polygon. Use <code>ST_Centroid</code> when you need the geometric center.</p>
    <p>The function also accepts points, multipoints and linestrings. It returns NULL for empty or NULL input. The result keeps the spatial reference of the input.</p>

    <h2 id="normalize">Compare geometries in a consistent order</h2>
    <Code lang="sql">{`SELECT ST_AsText(ST_Normalize(
    ST_GeometryFromText('LINESTRING (4 1, 2 2, 1 1)')
)) AS normalized`}</Code>
    <p>The result is <code>LINESTRING (1 1, 2 2, 4 1)</code>. Reversing the input gives the same result. Use <code>ST_Normalize</code> for points, multipoints, linestrings and polygons. It sorts multipoints, chooses a line direction and orders polygon rings. The outer ring runs clockwise and holes run counterclockwise. It preserves duplicates and the spatial reference. It does not repair invalid shapes.</p>

    <h2 id="statement-clock">Read the statement time</h2>
    <Code lang="sql">{`SELECT CURRENT_DATE AS today, CURRENT_TIMESTAMP AS started_at,
       now() = CURRENT_TIMESTAMP AS same_instant`}</Code>
    <p>The coordinator samples the clock once when planning the statement. <code>now()</code> and <code>CURRENT_TIMESTAMP</code> return the same UTC instant with millisecond precision. <code>CURRENT_DATE</code> returns the UTC date. Use these expressions without a table to check the clock in SQL Lab.</p>
    <p>The T-SQL functions <code>GETDATE()</code>, <code>GETUTCDATE()</code>, <code>SYSDATETIME()</code> and <code>SYSUTCDATETIME()</code> return the UTC clock reading without a time zone. Kaveon retains microseconds for these calls.</p>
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
