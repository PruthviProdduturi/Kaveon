import Link from "next/link";
import { Callout, PageHeader, Pager } from "../../../../components/docs/prose";

export const metadata = { title: "Engine capabilities", description: "Implemented Kaveon Engine capabilities, planned work, and remaining qualification boundaries." };

const available = [
  {
    domain: "SQL language",
    title: "A bounded analytical SQL surface",
    body: "Read queries, joins, aggregates, nested queries, windows, set operations, complex types, and metadata statements are implemented within the combinations documented in the compatibility reference.",
    href: "/docs/engine/sql",
    link: "SQL and execution",
  },
  {
    domain: "Planning",
    title: "Inspectable plans and measured runs",
    body: "EXPLAIN exposes supported logical and distributed plans. EXPLAIN ANALYZE executes the statement and reports measured analysis, planning, execution, and stage details.",
    href: "/docs/engine/optimizer",
    link: "Query optimization",
  },
  {
    domain: "Optimization",
    title: "Prune work when the evidence is safe",
    body: "Supported filter and projection pushdown, Parquet file and row-group pruning, source statistics, bounded join reordering, shared join-key extraction across OR branches in a supported two-scan shape, distribution choices, and selected exact runtime filters.",
    href: "/docs/engine/optimizer",
    link: "Optimizer rules and limits",
  },
  {
    domain: "Distributed runtime",
    title: "Coordinator-planned work across workers",
    body: "Supported scans, joins, aggregations, sorting, windows, and set operations can run as stages with bounded Arrow exchange, task tracking, cancellation, and selected worker-loss retry behavior.",
    href: "/docs/engine/distributed",
    link: "Distributed runtime",
  },
  {
    domain: "Lake storage",
    title: "Read supported data in place",
    body: "Read Parquet, pinned Delta snapshots and supported Iceberg snapshots. Delta reads include protocol 1 and a subset of protocol 3 with timestamps without a time zone.",
    href: "/docs/engine/storage",
    link: "Formats and storage boundaries",
  },
  {
    domain: "Parquet maintenance",
    title: "Compact and cluster Parquet tables",
    body: "Admin-only OPTIMIZE rewrites selected Parquet files, supports clustering and bounded file selection, and reports the before/after layout. Delta and Iceberg rewrites are refused because their log or manifest protocols are not written by the Engine.",
    href: "/docs/engine/storage#parquet-maintenance",
    link: "Parquet maintenance behavior",
  },
  {
    domain: "Table statistics",
    title: "Collect and inspect planning statistics",
    body: "ANALYZE records supported table and column statistics; SHOW STATS and DESCRIBE DETAIL expose table facts used to inspect planning inputs and storage metadata.",
    href: "/docs/engine/optimizer#statistics-and-freshness",
    link: "Statistics and freshness",
  },
  {
    domain: "Aggregate acceleration",
    title: "Declared-shape, versioned aggregate cubes",
    body: "Build bounded cells for explicitly declared dimensions, measures, and time grains. Exact additive aggregates and declared approximate-distinct sketches can answer eligible query shapes without a source-row scan; all other shapes use the regular plan.",
    href: "/docs/engine/cubes",
    link: "Aggregate cube behavior and limits",
  },
  {
    domain: "Resource control",
    title: "Bound admission and retained operator state",
    body: "Admission queues, resource groups, query and operator memory reservations, selected aggregate/join/sort spill paths, exchange quotas, and cleanup are implemented with explicit configuration limits.",
    href: "/docs/engine/memory",
    link: "Memory and resource controls",
  },
  {
    domain: "Query results",
    title: "Cache complete results safely within one coordinator",
    body: "A bounded in-memory result cache reuses eligible completed results when query, authorization, catalog, source, parameter, and session determinants match. Paged results bypass it.",
    href: "/docs/engine/caching",
    link: "Result cache behavior",
  },
  {
    domain: "Catalog metadata",
    title: "A native catalog for analytical definitions",
    body: "The Engine stores catalog and table definitions, revisions, statistics, and audit metadata in coordinator-local SQLite/WAL. This is a single-coordinator metadata authority.",
    href: "/docs/engine/storage",
    link: "Catalog and metadata ownership",
  },
  {
    domain: "Clients and access",
    title: "Connect through Engine interfaces",
    body: "The Engine exposes its statement API and a bounded Trino-protocol surface. The Kaveon CLI provides a remote SQL session; configured principals, roles, catalog access, and TLS govern the deployment boundary.",
    href: "/docs/api-reference",
    link: "API and client reference",
  },
  {
    domain: "Operations and visibility",
    title: "Inspect live work and runtime health",
    body: "Health and readiness, node and cluster status, bounded query history, query/task/exchange details, cancellation, metrics, audit events, and cache statistics are exposed through the Engine interfaces.",
    href: "/docs/operations",
    link: "Operations and runtime surfaces",
  },
];

const comingSoon = [
  {
    title: "Broader cost-based planning",
    body: "Extend cardinality and cost estimates, join-order search, and distribution choices beyond the current bounded rules and supported graph shapes.",
  },
  {
    title: "Adaptive execution and wider runtime filtering",
    body: "Use observed execution information to adjust more query plans and carry runtime filters across more joins, scans, formats, and storage paths.",
  },
  {
    title: "Streaming exchange with pipeline backpressure",
    body: "Feed received exchange data incrementally into downstream operators and qualify bounded in-flight work under sustained multi-worker load.",
  },
  {
    title: "Broader SQL compatibility",
    body: "Expand SQL, function, coercion, client-result, error, and T-SQL/Fabric-shaped compatibility beyond the exact combinations listed in the current reference. Full SQL Server or Fabric Warehouse compatibility is not available today.",
  },
  {
    title: "Federated query planning across sources",
    body: "Plan and execute one query across lake tables and external database sources. Registering an external source or passing a query through to it does not provide distributed cross-source joins today.",
  },
  {
    title: "Format-native lake writes and transactions",
    body: "Add general lake-table DML only with the owning format's commit protocol, concurrent-writer protection, conflict handling, and restart/recovery semantics. The current analytical Engine does not provide general INSERT, UPDATE, DELETE, or MERGE over Parquet, Delta, or Iceberg tables.",
  },
  {
    title: "Delta and Iceberg table maintenance",
    body: "Extend layout maintenance through the format-owned transaction protocols. Current OPTIMIZE rewrites Parquet only; Delta and Iceberg rewrites are refused because the Engine does not publish their log or manifest commits.",
  },
  {
    title: "Multi-coordinator metadata and recovery",
    body: "Design shared catalog consistency, coordinator failover, durable metadata recovery, and in-flight query behavior before supporting multiple active coordinators.",
  },
];

const qualification = [
  "Repeated cold and warm performance comparisons across representative query shapes and concurrency levels.",
  "High-skew joins and aggregates, sustained mixed workloads, larger worker pools, spill pressure, and disk-exhaustion recovery.",
  "Provider-specific cloud identity, permission changes, storage faults, restart, and upgrade/rollback behavior.",
  "Backup/restore and disaster-recovery exercises for the Engine catalog and deployment state.",
];

export default function EngineCapabilitiesDocs() {
  return <div className="docs-prose engine-capabilities-page">
    <PageHeader
      eyebrow="Kaveon Engine · product capabilities"
      title="Engine capabilities"
      lead="A precise view of the Engine’s implemented behavior, planned capabilities, and the workload evidence still required to qualify broader claims."
    />

    <section className="engine-capability-intro" aria-label="How to read this page">
      <div><span className="engine-capability-status available">Available · bounded</span><p>Implemented within the specific SQL, type, format, and execution boundaries described in its guide.</p></div>
      <div><span className="engine-capability-status soon">Coming soon</span><p>Planned Engine work that is not part of the current available capability.</p></div>
      <div><span className="engine-capability-status evidence">Qualification</span><p>Implemented behavior whose scale, cloud, reliability, or performance envelope still needs evidence.</p></div>
    </section>

    <section className="engine-capabilities-section" aria-labelledby="available-capabilities">
      <div className="engine-capabilities-heading"><span className="engine-capability-status available">Available · bounded</span><h2 id="available-capabilities">What the Engine does today</h2><p>Each capability below links to its exact behavior and exclusions. “Available” does not mean every combination or deployment has been qualified.</p></div>
      <div className="engine-capabilities-grid">{available.map((item, index) => <article className="engine-capability-card" key={item.domain}>
        <div className="engine-capability-card-top"><span>{String(index + 1).padStart(2, "0")}</span><small>{item.domain}</small></div>
        <h3>{item.title}</h3><p>{item.body}</p><Link href={item.href}>{item.link}<i aria-hidden="true">↗</i></Link>
      </article>)}</div>
    </section>

    <section className="engine-capabilities-section" aria-labelledby="coming-soon">
      <div className="engine-capabilities-heading"><span className="engine-capability-status soon">Coming soon</span><h2 id="coming-soon">Planned Engine work</h2><p>These are future capabilities, not current product claims. They will move into Available only after implementation and documented scope review.</p></div>
      <div className="engine-roadmap-list">{comingSoon.map((item, index) => <article key={item.title}>
        <span>{String(index + 1).padStart(2, "0")}</span><div><h3>{item.title}</h3><p>{item.body}</p></div><b>COMING SOON</b>
      </article>)}</div>
    </section>

    <section className="engine-capabilities-section" aria-labelledby="qualification-work">
      <div className="engine-capabilities-heading"><span className="engine-capability-status evidence">Evidence required</span><h2 id="qualification-work">Implemented does not mean fully qualified</h2><p>Keep feature availability separate from the evidence needed to make a performance or production-readiness claim.</p></div>
      <ul className="engine-qualification-list">{qualification.map((item) => <li key={item}>{item}</li>)}</ul>
      <Callout type="note">Qualification is tied to an identified build, client, immutable input, storage path, resource envelope, and test procedure. See <Link href="/docs/engine/qualification">Qualification boundaries</Link> before interpreting a result.</Callout>
    </section>

    <Pager prev={{ href: "/docs/engine/architecture", title: "Architecture" }} next={{ href: "/docs/engine/sql", title: "SQL and execution" }} />
  </div>;
}
