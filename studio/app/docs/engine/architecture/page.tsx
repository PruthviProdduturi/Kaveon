import { Callout, Code, Diagram, PageHeader, Pager } from "../../../../components/docs/prose";

export const metadata = { title: "Engine architecture" };

export default function EngineArchitectureDocs() {
  return <div className="docs-prose">
    <PageHeader
      eyebrow="Engine"
      title="Architecture"
      lead="A SQL request is resolved and planned once by the coordinator, divided into validated stages, and executed by workers over Arrow batches. The coordinator owns query control; workers own data processing."
    />

    <Diagram
      src="/docs/architecture/kaveon-engine-architecture.svg"
      alt="Kaveon Engine architecture: SQL clients and Studio reach a coordinator that plans work for a worker pool; workers exchange Arrow data and read customer-owned lake files."
      caption="One coordinator plans and supervises a query. Workers scan the pinned source snapshot and execute assigned fragments. The Engine catalog is coordinator-local metadata; customer table data remains in its storage."
    />

    <h2>System boundaries</h2>
    <p>Kaveon Engine is the analytical SQL runtime. It is a separate service from Studio, the FastAPI control plane, and KaveonDB product-record storage. A deployment can connect them, but each has a distinct responsibility and failure boundary.</p>
    <table>
      <thead><tr><th>Component</th><th>Owns</th><th>Boundary</th></tr></thead>
      <tbody>
        <tr><td>SQL clients</td><td>Kaveon CLI and supported HTTP clients submit SQL directly to the Engine endpoint. Studio uses the platform API and its Engine bridge.</td><td>The bridge forwards the signed-in principal and role when configured. Direct clients use the Engine&apos;s configured authentication and transport settings.</td></tr>
        <tr><td>Coordinator</td><td>Catalog resolution, parsing and binding, optimization, stage construction, admission, scheduling, cancellation, query history, result cache, and root-result delivery.</td><td>One coordinator owns its catalog metadata. Multiple coordinators do not share a consistent catalog or provide active-active failover.</td></tr>
        <tr><td>Workers</td><td>Validate executable fragments, scan assigned splits, run physical operators, exchange partitions, and report task results and metrics.</td><td>Workers execute the plan; they do not own the SQL session or product metadata.</td></tr>
        <tr><td>Lake storage</td><td>Customer-owned Parquet files and supported table-format snapshots, read in place through a registered Engine catalog.</td><td>Format features and provider qualification vary. See <a href="/docs/engine/storage">Storage and catalogs</a>.</td></tr>
        <tr><td>Engine catalog</td><td>Catalog, schema, table definitions and Engine metadata persisted in coordinator-local SQLite/WAL.</td><td>It is not a shared multi-coordinator metastore or KaveonDB&apos;s transactional product-record store.</td></tr>
        <tr><td>KaveonDB</td><td>Transactional Studio records such as datasets, charts, dashboards, and other product objects.</td><td>A separate authority and service boundary; it is not used as the Engine&apos;s SQL catalog.</td></tr>
      </tbody>
    </table>

    <h2>Query lifecycle</h2>
    <Diagram
      src="/docs/architecture/kaveon-engine-pipeline.svg"
      alt="Seven stages of a Kaveon Engine query: receive, resolve and bind, optimize, build stages, schedule, execute on workers, and return the root result with telemetry."
      caption="Data exchange occurs only when the physical plan requires repartition or broadcast. The result cache can bypass execution and must be controlled during performance comparisons."
    />
    <ol>
      <li><strong>Receive.</strong> A client submits a statement and session settings to the coordinator. The request is associated with its authenticated principal and client context.</li>
      <li><strong>Resolve and bind.</strong> The coordinator resolves catalog objects against a query snapshot, then parses and binds names, types, and supported SQL forms. Invalid or unsupported statements fail before worker execution.</li>
      <li><strong>Optimize.</strong> The optimizer applies supported rewrites and uses available statistics and source metadata to select a physical plan. Pushdown and pruning are conservative: uncertain metadata must not discard rows.</li>
      <li><strong>Build stages.</strong> The physical plan becomes a stage graph. The coordinator serializes versioned executable fragments and assigns deterministic scan partitions and exchange destinations.</li>
      <li><strong>Admit and schedule.</strong> Query and resource-group limits govern admission. The coordinator sends tasks to eligible workers and tracks retries, cancellation, and completion.</li>
      <li><strong>Read and execute.</strong> Workers read their assigned files and process columnar Arrow batches with the supported scan, filter, projection, join, aggregate, sort, window, and set operators.</li>
      <li><strong>Exchange when needed.</strong> Distributed joins and aggregates repartition or broadcast data through bounded Arrow IPC exchange. The current receiver materializes a complete exchange payload before decoding it.</li>
      <li><strong>Return and record.</strong> The coordinator collects the root result, applies the requested result-delivery mode, and records query state and execution telemetry.</li>
    </ol>

    <h2>Request paths</h2>
    <h3>Direct SQL</h3>
    <p>The CLI or a supported SQL client connects to the Engine coordinator. The coordinator&apos;s SQL endpoint owns the query lifecycle; the CLI is a client and does not run the distributed plan locally unless its explicit embedded mode is selected.</p>
    <Code lang="text">{`SQL client / Kaveon CLI
        │ SQL + session context
        ▼
Engine coordinator ── fragments ──► worker pool
        ▲                                │
        └──────── result + query ID ────┘`}</Code>

    <h3>Studio and DLM</h3>
    <p>Studio sends analytical requests to FastAPI. When the Engine bridge is configured, FastAPI forwards supported SQL to the Engine and carries the principal and role context. The DLM can answer eligible questions from compiled dataset context or route supported live SQL through the bridge; those are distinct paths.</p>
    <Code lang="text">{`Studio → FastAPI → Engine bridge → coordinator → workers → lake
          └──── identity and platform policy ────┘`}</Code>
    <p>The Engine bridge uses <code>KAVEON_ENGINE_URL</code> and the configured service credential. See <a href="/docs/api-reference">API Reference</a>, <a href="/docs/auth">Authentication and access</a>, and <a href="/docs/dlm">Data Language Model</a>.</p>

    <h2>Planning and execution crates</h2>
    <table>
      <thead><tr><th>Crate</th><th>Responsibility</th></tr></thead>
      <tbody>
        <tr><td><code>core</code></td><td>Shared SQL/runtime types, plans, executable fragments, catalog contracts, memory accounting, and telemetry.</td></tr>
        <tr><td><code>sql</code></td><td>SQL parsing and logical-plan construction for the supported language boundary.</td></tr>
        <tr><td><code>optim</code></td><td>Name/type binding, logical rewrites, statistics-aware choices, and physical-planning support.</td></tr>
        <tr><td><code>storage</code></td><td>Local and object-store readers, table snapshots, split planning, pruning, and scan metrics.</td></tr>
        <tr><td><code>exec</code></td><td>Arrow-based physical operators, local parallel execution, spill-aware operators, and aggregate state.</td></tr>
        <tr><td><code>catalog</code></td><td>Coordinator-local SQLite/WAL catalog metadata and catalog lifecycle.</td></tr>
        <tr><td><code>server</code></td><td>Coordinator and worker APIs, scheduling, exchange, result delivery, security, and operations.</td></tr>
        <tr><td><code>cli</code></td><td>Remote Engine client, interactive shell, and explicitly selected embedded local mode.</td></tr>
      </tbody>
    </table>

    <h2>Startup and readiness</h2>
    <ol>
      <li>Load the TOML configuration and environment overrides.</li>
      <li>Read process/container memory limits and initialize admission and query memory controls.</li>
      <li>Open and migrate the native catalog, then reconstruct its in-memory planning view.</li>
      <li>Initialize query history, result cache, lifecycle tracking, and exchange state.</li>
      <li>Bind the configured HTTP or HTTPS endpoint. Workers register and heartbeat with the coordinator.</li>
    </ol>
    <p>Coordinator readiness establishes that its required local state is usable. Worker health establishes process availability, not that every query shape or storage provider is qualified. Compose and Helm defaults are deployment inputs, not evidence of a specific production topology; see <a href="/docs/installation">Deploy Kaveon</a> and <a href="/docs/operations">Operations</a>.</p>

    <h2>Reliability boundaries</h2>
    <Callout type="warn">
      The current architecture is single-coordinator. Selected worker/task failures can be retried, and admission, memory, exchange, spill, and cancellation are bounded by configuration. Coordinator high availability, shared catalog consistency, streaming exchange directly into consumers, and full crash-recovery semantics are not established by that design. TLS and authentication mechanisms are implemented; identity rotation, tenant isolation, and cloud fault recovery need deployment-specific qualification.
    </Callout>
    <p>Result rows are materialized by default; clients can request paged delivery. A successful local query or a multi-worker test demonstrates only its recorded image, query, topology, and storage path. Use <a href="/docs/engine/qualification">Qualification</a> for the evidence standard and <a href="/docs/engine/capabilities">Engine features</a> for the feature map.</p>

    <Pager prev={{ href: "/docs/engine", title: "Engine overview" }} next={{ href: "/docs/engine/capabilities", title: "Features" }} />
  </div>;
}
