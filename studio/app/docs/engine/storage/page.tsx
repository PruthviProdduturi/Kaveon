import { Callout, PageHeader, Pager } from "../../../../components/docs/prose";

export const metadata = { title: "Storage and Catalogs" };

export default function StorageCatalogDocs() { return <div className="docs-prose">
  <PageHeader eyebrow="Engine" title="Storage and catalogs" lead="Kaveon Engine reads supported lake files in place and pins each query to a consistent table snapshot." />

  <h2>Format and location scope</h2>
  <table><thead><tr><th>Format</th><th>Local files</th><th>ADLS Gen2</th><th>S3</th><th>Boundary</th></tr></thead><tbody>
    <tr><td>Parquet file or directory</td><td>Available</td><td>Implemented; qualify the credential and deployment path before production use</td><td>Implemented for supported object-store paths; live deployment qualification remains</td><td>Projection, conservative row-group pruning, and documented Hive-style directory layouts.</td></tr>
    <tr><td>Delta Lake</td><td>Available for supported protocol features</td><td>Supported for the documented read path; identity rotation, broader listing cases, and recovery need separate qualification</td><td>Supported protocol features; live deployment and recovery qualification remain</td><td>Snapshot reads from supported JSON logs and classic/multipart v1 checkpoints. Unsupported table features fail explicitly.</td></tr>
    <tr><td>Apache Iceberg</td><td>Read-only supported snapshots</td><td>Read-only supported snapshots; deployment qualification remains</td><td>Read-only supported snapshots; deployment qualification remains</td><td>Uses a supplied metadata JSON pointer and field IDs. Delete files and other unsupported metadata features are refused.</td></tr>
  </tbody></table>

  <h2>Read path</h2>
  <p>Readers stream Arrow batches, validate projected columns, and use available metadata to skip irrelevant files, row groups, and pages. Delta versions and Iceberg snapshots are pinned for a query so retries use the same logical input. Provider support does not imply that every credential path, storage operation, or failure mode is deployment-qualified.</p>

  <h2 id="engine-catalog">Two metadata boundaries</h2>
  <ul>
    <li><strong>Engine catalog:</strong> coordinator-local SQLite/WAL stores catalog and table definitions, schemas, revisions, statistics, and audit metadata. Planning uses a reconstructed in-memory snapshot. This is a single-coordinator design; it does not provide active-active catalog consistency.</li>
    <li><strong>KaveonDB product state:</strong> datasets, charts, dashboards, and other product records use KaveonDB&apos;s transaction authority. The Engine&apos;s SQLite catalog is separate and does not replace that product store.</li>
  </ul>

  <Callout type="note">Catalog adapters for external metastores are not shipped. Kaveon Engine resolves its native catalog definitions; storage credentials come from configured identity or credential providers rather than being stored as secrets in table definitions.</Callout>
  <Pager prev={{ href: "/docs/engine/distributed", title: "Distributed Runtime" }} next={{ href: "/docs/memory", title: "Engine Memory" }} />
</div>; }
