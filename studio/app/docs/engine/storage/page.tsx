import { Callout, Code, PageHeader, Pager } from "../../../../components/docs/prose";

export const metadata = { title: "Storage and Catalogs" };

export default function StorageCatalogDocs() { return <div className="docs-prose">
  <PageHeader eyebrow="Kaveon Engine" title="Storage and catalogs" lead="Kaveon Engine reads supported lake files in place and pins each query to a consistent table snapshot." />

  <h2>Format and location scope</h2>
  <div className="engine-table-scroll"><table><thead><tr><th>Format</th><th>Local files</th><th>ADLS Gen2</th><th>S3</th><th>Boundary</th></tr></thead><tbody>
    <tr><td>Parquet file or directory</td><td>Available</td><td>Implemented; qualify the credential and deployment path before production use</td><td>Implemented for supported object-store paths; live deployment qualification remains</td><td>Projection, conservative row-group pruning, and documented Hive-style directory layouts.</td></tr>
    <tr><td>Delta Lake</td><td>Available for supported protocol features</td><td>Supported for the documented read path; identity rotation, broader listing cases, and recovery need separate qualification</td><td>Supported protocol features; live deployment and recovery qualification remain</td><td>JSON commits and classic or multipart v1 checkpoints. See <a href="#delta-versions">Delta table versions</a>.</td></tr>
    <tr><td>Apache Iceberg</td><td>Read-only supported snapshots</td><td>Read-only supported snapshots; deployment qualification remains</td><td>Read-only supported snapshots; deployment qualification remains</td><td>Uses a supplied metadata JSON pointer and field IDs. Delete files and other unsupported metadata features are refused.</td></tr>
  </tbody></table></div>

  <h2>Read path</h2>
  <p>Readers stream Arrow batches, validate projected columns, and use available metadata to skip irrelevant files, row groups, and pages. Delta versions and Iceberg snapshots are pinned for a query so retries use the same logical input. Provider support does not imply that every credential path, storage operation, or failure mode is deployment-qualified.</p>

  <h2 id="delta-versions">Delta table versions</h2>
  <p>A snapshot number counts commits from zero. Snapshot 1 is the second commit. The protocol version describes the features a reader must understand. A checkpoint stores the state of a snapshot so the reader can skip older commits.</p>
  <ul>
    <li><strong>Reader protocol 1</strong> supports tables without reader features.</li>
    <li><strong>Reader protocol 3</strong> requires writer protocol 7 and both feature lists. Kaveon accepts an empty reader list or <code>timestampNtz</code> alone. A <code>timestamp_ntz</code> column requires that feature in both lists. Kaveon preserves its wall-clock value to microseconds without converting it to UTC.</li>
  </ul>
  <p>Reader protocol 2 is unsupported. Use flat tables with matching Parquet and Delta schemas. Column mapping, deletion vectors, partition reconstruction and v2 checkpoint sidecars are unsupported. The new timestamp path has been tested locally.</p>

  <h2>Lake reads and external SQL sources</h2>
  <p>Registered lake catalogs are resolved and scanned by Kaveon Engine. A registered external SQL database follows the platform&apos;s passthrough connection path; the Engine does not plan a join across a lake table and an external database today. Read the <a href="/docs/connectors">connector scope</a> before designing a multi-source query.</p>

  <h2 id="parquet-maintenance">Parquet layout maintenance</h2>
  <p><code>OPTIMIZE</code> is an admin-only Parquet rewrite. It compacts files and can apply the table&apos;s configured clustering and Bloom-filter layout. The optional <code>WHERE</code> predicate selects whole files using partition values and footer statistics; it does not select or rewrite individual rows.</p>
  <Code lang="sql">{`-- Rewrite selected Parquet files using the table's registered layout.
OPTIMIZE warehouse.sales.events
  WITH (row_group_rows = 500000)
  WHERE event_date >= DATE '2026-01-01';`}</Code>
  <p>The rewrite stages output, publishes a recovery manifest, replaces the selected files, and removes the manifest after completion. An interrupted rewrite is finished or rolled back when the table is next opened. The result reports files and bytes before and after. A plain Parquet directory has no transactional snapshot: a query planned during publication can observe old and new files together.</p>
  <Callout type="warn">This operation does not write Delta logs or Iceberg manifests. Delta and Iceberg rewrites are rejected; use the writer that owns each format&apos;s transaction protocol. The Engine also does not provide general lake-table <code>INSERT</code>, <code>UPDATE</code>, <code>DELETE</code>, or <code>MERGE</code>.</Callout>

  <h2>Two metadata boundaries</h2>
  <ul>
    <li><strong>Engine catalog:</strong> coordinator-local SQLite/WAL stores catalog and table definitions, schemas, revisions, statistics, and audit metadata. Planning uses a reconstructed in-memory snapshot. This is a single-coordinator design; it does not provide active-active catalog consistency.</li>
    <li><strong>KaveonDB product state:</strong> datasets, charts, dashboards, and other product records use KaveonDB&apos;s transaction authority. The Engine&apos;s SQLite catalog is separate and does not replace that product store.</li>
  </ul>

  <h2>Statistics and aggregate cubes</h2>
  <p>Table statistics and declared-shape aggregate cubes are versioned against the registered source identity. Statistics inform planning; cubes hold only explicitly declared groupings and measures for eligible aggregate queries. A cube is not the source of truth, and a query that does not match its supported shape follows the regular scan path. See <a href="/docs/engine/cubes">Declared-shape aggregate cubes</a> for build, refresh, and query boundaries.</p>

  <Callout type="note">Catalog adapters for external metastores are not shipped. Kaveon Engine resolves its native catalog definitions; storage credentials come from configured identity or credential providers rather than being stored as secrets in table definitions.</Callout>
  <Pager prev={{ href: "/docs/engine/distributed", title: "Distributed runtime" }} next={{ href: "/docs/engine/memory", title: "Memory and resource controls" }} />
</div>; }
