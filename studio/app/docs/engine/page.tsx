import { Callout, Diagram, PageHeader } from "../../../components/docs/prose";

export const metadata = { title: "Kaveon Engine" };

export default function EngineDocs() {
  return <div className="docs-prose">
    <PageHeader
      eyebrow="Engine"
      title="Kaveon Engine"
      lead="A distributed SQL engine written in Rust, built on Arrow’s columnar execution model. The coordinator plans each query; workers process data from registered lake tables."
    />

    <Callout type="note">
      Kaveon Engine is available for the SQL, storage, and execution boundaries documented here. Production behavior depends on the exact query, data format, provider, image, and topology; a capability label is not a workload-wide performance or availability guarantee.
    </Callout>

    <h2>Architecture at a glance</h2>
    <p>A client submits SQL to the coordinator. The coordinator resolves a catalog snapshot, binds and optimizes the statement, builds a stage graph, and schedules validated fragments. Workers read their assigned data, execute Arrow operators, and exchange partitions when the plan requires it. Results and query telemetry return through the coordinator.</p>
    <Diagram
      src="/docs/architecture/kaveon-engine-architecture.svg"
      alt="Kaveon Engine coordinator and worker architecture with SQL clients, Arrow execution, customer lake storage, and the separate KaveonDB product-record service"
      caption="The Engine catalog is coordinator-local metadata. KaveonDB stores Studio product records separately; lake table data stays in the registered storage location."
    />
    <p><a href="/docs/engine/architecture">Read the architecture and query lifecycle</a>, including the coordinator/worker boundary, startup sequence, and current reliability limits.</p>

    <h2>Features</h2>
    <p>Explore the <a href="/docs/engine/capabilities">feature map</a>, then open a guide for the behavior, examples, and limits of each Engine subsystem.</p>
    <table>
      <thead><tr><th>Area</th><th>What it covers</th><th>Guide</th></tr></thead>
      <tbody>
        <tr><td>SQL language and execution</td><td>Supported statements, data types, Arrow operators, result schemas, and client-visible errors.</td><td><a href="/docs/engine/sql">SQL and execution</a> · <a href="/docs/sql-compatibility">SQL compatibility</a></td></tr>
        <tr><td>Query optimization</td><td>Binding, rewrite rules, statistics, predicate and projection pushdown, join choices, pruning, and plan inspection.</td><td><a href="/docs/engine/optimizer">Query optimization</a></td></tr>
        <tr><td>Statistics and precomputed answers</td><td>Source-versioned statistics, optimizer estimates, and bounded answers that avoid selected scans.</td><td><a href="/docs/engine/statistics">Statistics and precomputed answers</a></td></tr>
        <tr><td>Distributed execution</td><td>Stages, fragments, task placement, Arrow exchange, retries, cancellation, and recovery boundaries.</td><td><a href="/docs/engine/distributed">Distributed runtime</a></td></tr>
        <tr><td>Storage and catalogs</td><td>Registered catalogs, Parquet and table-format snapshots, object-store paths, splits, and metadata.</td><td><a href="/docs/engine/storage">Storage and catalogs</a></td></tr>
        <tr><td>Memory and resource controls</td><td>Admission, reservations, resource groups, spill, exchange bounds, and process limits.</td><td><a href="/docs/memory">Memory management</a></td></tr>
        <tr><td>Configuration and operations</td><td>Engine settings, deployment controls, health, query inspection, and operational boundaries.</td><td><a href="/docs/engine/configuration">Configuration</a> · <a href="/docs/operations">Operations</a></td></tr>
        <tr><td>Qualification</td><td>How correctness, performance, scalability, and reliability claims are tested and scoped.</td><td><a href="/docs/engine/qualification">Qualification</a></td></tr>
      </tbody>
    </table>

    <h2>How Engine fits into Kaveon</h2>
    <p>Studio and the DLM use the platform API. When configured, FastAPI sends supported analytical SQL through the Engine bridge. The Kaveon CLI and supported SQL clients can connect to the Engine endpoint directly. KaveonDB remains a separate transactional authority for Studio product records; it is not the Engine catalog.</p>
    <p>Start with the <a href="/docs/quickstart">Quickstart</a>, choose an installation path in <a href="/docs/installation">Deploy Kaveon</a>, or install and connect with the <a href="/docs/cli">Kaveon CLI</a>.</p>

    <h2>Readiness and evidence</h2>
    <p>Feature documentation describes implementation boundaries. Qualification is tied to an identified build, data snapshot, query corpus, resources, and topology. The <a href="/docs/engine/qualification">qualification page</a> explains the evidence standard; the <a href="/docs/engine/capabilities">capability map</a> separates what is available from work still being qualified.</p>
  </div>;
}
