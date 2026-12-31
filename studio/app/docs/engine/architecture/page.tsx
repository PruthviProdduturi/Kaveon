import Link from "next/link";
import { Callout, PageHeader, Pager } from "../../../../components/docs/prose";

export const metadata = {
  title: "Kaveon Engine architecture",
  description: "System architecture, query lifecycle, data movement, metadata ownership, and runtime boundaries of Kaveon Engine.",
};

const lifecycle = [
  { n: "01", title: "Connect", owner: "Client boundary", body: "A SQL client opens a session over a configured Engine interface. Authentication and transport settings are installation-specific." },
  { n: "02", title: "Resolve and bind", owner: "Coordinator", body: "The coordinator resolves names against its catalog snapshot, checks access, binds types, and rejects unsupported or unsafe forms." },
  { n: "03", title: "Optimize and plan", owner: "Coordinator", body: "Supported rules transform the logical plan; the planner selects local or distributed operators and builds the executable stage graph." },
  { n: "04", title: "Schedule and execute", owner: "Coordinator + workers", body: "Admission limits bound accepted work. The coordinator assigns validated fragments; workers read their assigned input and execute columnar operators." },
  { n: "05", title: "Exchange and finish", owner: "Workers + coordinator", body: "Dependent stages exchange bounded Arrow partitions. Final aggregation or ordering completes, then the coordinator collects and returns the result." },
];

const components = [
  { name: "SQL", role: "Parser and binder", boundary: "Parses statements, resolves names and types, and produces logical plans. Parser acceptance alone does not establish executable support." },
  { name: "optim", role: "Logical and physical planning", boundary: "Applies implemented rewrite and cost rules, then chooses supported local or distributed operator shapes." },
  { name: "core", role: "Shared execution contracts", boundary: "Defines typed expressions, plans, fragments, operators, statistics, and versioned worker messages." },
  { name: "storage", role: "Lake readers and source identity", boundary: "Reads supported local and object-storage Parquet/Delta inputs and bounded read-only Iceberg snapshots." },
  { name: "exec", role: "Columnar operators", boundary: "Executes typed Arrow batches for supported scans, projections, joins, aggregates, windows, ordering, and set operations." },
  { name: "server", role: "Coordinator and worker services", boundary: "Owns statement APIs, scheduling, task execution, exchange, result delivery, query state, and operational endpoints." },
  { name: "catalog", role: "Engine metadata", boundary: "Persists native catalog definitions and related metadata in coordinator-local SQLite/WAL; it is not a shared HA catalog." },
  { name: "cli", role: "Remote client", boundary: "Connects to the Engine interfaces and submits SQL; it does not embed the query runtime." },
];

const failureModel = [
  { event: "Task failure", current: "Retry is bounded by task and stage policies; selected worker-loss cases can reassign work and recreate affected exchange output.", boundary: "Not a guarantee for every operator, failure cause, or exhausted retry budget." },
  { event: "Query cancellation", current: "Cancellation is propagated to active work and query-scoped state is cleaned up.", boundary: "Client-disconnect timing and every protocol path require deployment qualification." },
  { event: "Coordinator restart or loss", current: "The native catalog is durable on its configured coordinator volume; query orchestration has one coordinator authority.", boundary: "No multi-coordinator failover or durable recovery of in-flight queries is established." },
  { event: "Storage or spill fault", current: "Readers and spill paths return explicit errors when their operation cannot complete.", boundary: "Cloud outage, disk-full, and recovery behavior must be exercised for the exact provider and deployment." },
];

export default function EngineArchitectureDocs() {
  return <div className="docs-prose engine-architecture-page">
    <PageHeader
      eyebrow="Kaveon Engine"
      title="Architecture"
      lead="A coordinator plans the query. Workers execute eligible work in parallel. Lake data stays in its registered storage, while bounded Arrow exchange carries intermediate results between dependent stages."
    />

    <section className="engine-architecture-hero" aria-labelledby="engine-architecture-thesis">
      <div className="engine-architecture-hero-copy">
        <span className="engine-architecture-kicker">The system model</span>
        <h2 id="engine-architecture-thesis">Separate control, data, and product state.</h2>
        <p>The Engine coordinator owns query meaning and orchestration. Workers own assigned scan and operator work. The Engine catalog is coordinator-local metadata; KaveonDB is a separate transactional authority for Studio product records. They serve different workloads and are not interchangeable stores.</p>
      </div>
      <div className="engine-architecture-principles" aria-label="Architecture principles">
        <div><b>01</b><span>Control plane plans and schedules</span></div>
        <div><b>02</b><span>Workers execute columnar fragments</span></div>
        <div><b>03</b><span>Storage remains the data authority</span></div>
      </div>
    </section>

    <section aria-labelledby="engine-topology-title">
      <div className="engine-architecture-heading">
        <div className="engine-architecture-heading-copy">
          <span className="engine-architecture-kicker">System topology</span>
          <h2 id="engine-topology-title">How a query moves through Kaveon Engine</h2>
          <p>Solid arrows show the analytical query and data paths. The separate product-state boundary is deliberately outside the Engine scan path.</p>
        </div>
        <a className="engine-diagram-open" href="/docs/architecture/kaveon-engine-architecture.svg" target="_blank" rel="noreferrer">Open diagram at full size <span aria-hidden="true">↗</span></a>
      </div>
      <div className="engine-architecture-map" aria-label="Kaveon Engine architecture diagram">
        <article className="engine-map-node engine-map-client"><span>Request boundary</span><h3>SQL client</h3><p>Connect, submit SQL and session settings, fetch results, or cancel.</p></article>
        <div className="engine-map-flow engine-map-request"><span>SQL + session</span><b aria-hidden="true">→</b></div>
        <article className="engine-map-node engine-map-coordinator"><span>Control plane · one coordinator</span><h3>Resolve, plan, admit and schedule</h3><p>Bind the query against a catalog snapshot and assign supported fragments.</p></article>
        <div className="engine-map-flow engine-map-fragments"><span>Validated fragments</span><b aria-hidden="true">→</b></div>
        <article className="engine-map-node engine-map-workers"><span>Data plane · worker pool</span><h3>Execute columnar work</h3><p>Workers read assigned lake data directly and exchange bounded Arrow partitions when the plan requires it.</p></article>
        <div className="engine-map-data-paths">
          <article className="engine-map-node engine-map-storage"><span>Read path</span><h3>Registered lake storage</h3><p>Parquet and Delta; supported Iceberg snapshots are read-only.</p></article>
          <article className="engine-map-node engine-map-exchange"><span>Stage data path</span><h3>Arrow exchange</h3><p>Intermediate partitions move between dependent worker stages.</p></article>
        </div>
        <article className="engine-map-node engine-map-metadata"><span>Coordinator-local metadata</span><h3>Engine catalog · SQLite/WAL</h3><p>Catalog definitions and planning metadata; one coordinator owns this catalog.</p></article>
        <article className="engine-map-node engine-map-product"><span>Separate product-state authority</span><h3>KaveonDB transaction core</h3><p>Studio records such as datasets, charts, and dashboards. This is not the Engine&apos;s analytical table catalog.</p></article>
        <div className="engine-map-return">Final rows and status return to the client <b aria-hidden="true">↖</b></div>
      </div>
    </section>

    <section className="engine-architecture-section" aria-labelledby="engine-query-lifecycle">
      <div className="engine-architecture-heading"><span className="engine-architecture-kicker">Query lifecycle</span><h2 id="engine-query-lifecycle">From SQL submission to result delivery</h2><p>Every phase has a named owner; only eligible plan fragments move to workers.</p></div>
      <ol className="engine-query-stages">{lifecycle.map((stage) => <li key={stage.n}>
        <div className="engine-stage-index">{stage.n}</div><div className="engine-stage-body"><div><h3>{stage.title}</h3><span>{stage.owner}</span></div><p>{stage.body}</p></div>
      </li>)}</ol>
    </section>

    <section className="engine-architecture-section" aria-labelledby="engine-ownership">
      <div className="engine-architecture-heading"><span className="engine-architecture-kicker">Implementation map</span><h2 id="engine-ownership">The Engine’s internal boundaries</h2><p>The Rust workspace separates contracts, planning, storage, execution, and the services that connect them.</p></div>
      <div className="engine-boundary-grid">{components.map((item) => <article className="engine-boundary-card" key={item.name}>
        <span>{item.role}</span><h3><code>{item.name}</code></h3><p>{item.boundary}</p>
      </article>)}</div>
    </section>

    <section className="engine-architecture-section" aria-labelledby="engine-failure-model">
      <div className="engine-architecture-heading"><span className="engine-architecture-kicker">Reliability model</span><h2 id="engine-failure-model">What the runtime handles—and what still needs qualification</h2><p>Recovery mechanisms are bounded by their implementation, retry policy, storage path, and tested failure conditions.</p></div>
      <div className="engine-architecture-table-wrap"><table className="engine-architecture-table"><thead><tr><th>Event</th><th>Implemented behavior</th><th>Limit</th></tr></thead><tbody>{failureModel.map((item) => <tr key={item.event}><th scope="row">{item.event}</th><td>{item.current}</td><td>{item.boundary}</td></tr>)}</tbody></table></div>
      <Callout type="warn">Current architecture is single-coordinator. Shared metadata consistency, active coordinator failover, and recovery of in-flight queries are not established capabilities.</Callout>
    </section>

    <section className="engine-architecture-next" aria-label="Engine architecture guides">
      <div><span className="engine-architecture-kicker">Continue with a subsystem</span><h2>Read the detailed behavior</h2></div>
      <div className="engine-architecture-links">
        <Link href="/docs/engine/optimizer"><span>01</span><b>Query optimization</b><small>Rules, statistics, join planning</small><i>↗</i></Link>
        <Link href="/docs/engine/distributed"><span>02</span><b>Distributed runtime</b><small>Stages, fragments, exchange, retry</small><i>↗</i></Link>
        <Link href="/docs/engine/storage"><span>03</span><b>Storage and catalogs</b><small>Formats, snapshots, metadata</small><i>↗</i></Link>
      </div>
    </section>

    <Pager prev={{ href: "/docs/engine", title: "Kaveon Engine" }} next={{ href: "/docs/engine/capabilities", title: "Capabilities" }} />
  </div>;
}
