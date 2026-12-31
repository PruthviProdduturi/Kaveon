import Link from "next/link";
import { PageHeader } from "../../../components/docs/prose";

export const metadata = { title: "Kaveon Engine" };

const guides = [
  {
    title: "System design",
    items: [
      { label: "Architecture", title: "Engine architecture", description: "Trace the control plane, worker data plane, lake reads, exchange, and metadata boundaries.", href: "/docs/engine/architecture" },
      { label: "Capabilities", title: "Available, planned, and under qualification", description: "Review implemented behavior, planned work, and the evidence still required for broader claims.", href: "/docs/engine/capabilities" },
    ],
  },
  {
    title: "SQL and planning",
    items: [
      {
        label: "SQL",
        title: "SQL and execution",
        description: "Supported statements, types, operators, and execution behavior.",
        href: "/docs/engine/sql",
      },
      {
        label: "Compatibility",
        title: "SQL compatibility",
        description: "Exact query, function, and result behavior by supported scope.",
        href: "/docs/engine/sql-compatibility",
      },
      {
        label: "Optimizer",
        title: "Query optimization",
        description: "Statistics, pruning, pushdown, join planning, and plan inspection.",
        href: "/docs/engine/optimizer",
      },
      {
        label: "Acceleration",
        title: "Declared-shape aggregate cubes",
        description: "Precompute bounded groupings for eligible aggregate queries, with version-aware freshness and row-scan fallback.",
        href: "/docs/engine/cubes",
      },
    ],
  },
  {
    title: "Execution and data",
    items: [
      {
        label: "Runtime",
        title: "Distributed execution",
        description: "Stages, worker tasks, Arrow exchange, retry, and cancellation.",
        href: "/docs/engine/distributed",
      },
      {
        label: "Storage",
        title: "Storage and catalogs",
        description: "Registered sources, snapshots, formats, and metadata ownership.",
        href: "/docs/engine/storage",
      },
      {
        label: "Acceleration",
        title: "Result caching",
        description: "Cache identity, freshness, limits, and controls.",
        href: "/docs/engine/caching",
      },
      {
        label: "Resources",
        title: "Memory and resource controls",
        description: "Admission, accounting, spill, and execution safeguards.",
        href: "/docs/engine/memory",
      },
      {
        label: "Configuration",
        title: "Configure the Engine",
        description: "Set storage, resource, exchange, security, and result-cache behavior.",
        href: "/docs/engine/configuration",
      },
      {
        label: "Qualification",
        title: "Qualification and evidence",
        description: "Understand what a correctness, scale, reliability, or performance result proves.",
        href: "/docs/engine/qualification",
      },
    ],
  },
];

const engineStrengths = [
  {
    mark: "01",
    title: "Distributed SQL",
    description: "The coordinator plans a query and schedules supported stages across workers, with bounded Arrow exchange between them.",
    href: "/docs/engine/distributed",
    link: "How distributed execution works",
  },
  {
    mark: "02",
    title: "Columnar execution",
    description: "Arrow-based batches flow through typed operators for scans, filters, joins, aggregates, windows, and result shaping.",
    href: "/docs/engine/sql",
    link: "Explore SQL and execution",
  },
  {
    mark: "03",
    title: "Lake data in place",
    description: "Read supported Parquet and Delta data, plus read-only Iceberg snapshots, from the storage location you register.",
    href: "/docs/engine/storage",
    link: "See format and storage scope",
  },
  {
    mark: "04",
    title: "Inspectable query plans",
    description: "Use EXPLAIN and EXPLAIN ANALYZE to inspect planned work and measured execution details for supported queries.",
    href: "/docs/engine/optimizer",
    link: "Understand planning and optimization",
  },
];

const useCases = [
  {
    title: "Explore lake tables with SQL",
    description: "Filter, group, join, and inspect registered analytical data without first copying it into a separate warehouse.",
  },
  {
    title: "Run eligible work across workers",
    description: "Distribute supported scans, joins, and aggregations, and inspect which execution path a query selected.",
  },
  {
    title: "Understand the exact support boundary",
    description: "Check query, type, function, storage, and deployment qualification before building a workload on a capability.",
  },
];

export default function EngineDocs() {
  return <div className="docs-prose engine-home">
    <PageHeader
      title="Kaveon Engine"
      lead="A distributed columnar SQL engine, built in Rust and executed with vectorized Arrow operators."
    />

    <section className="engine-vision engine-product-hero" aria-labelledby="engine-vision-title">
      <div className="engine-product-copy">
        <div className="engine-kicker">Kaveon Engine · distributed columnar SQL</div>
        <h2 id="engine-vision-title">Plan once. Execute analytical work across workers.</h2>
        <p>
          Kaveon Engine is a native SQL runtime: its own parser, planner, optimizer, and distributed execution
          system turn supported statements into typed columnar work. Workers read registered Parquet and Delta
          data in place, with bounded read-only support for Iceberg snapshots. The Engine reports which work it
          plans and executes, so compatibility and performance can be assessed against the actual query path.
        </p>
        <div className="engine-product-links">
          <Link href="/docs/engine/sql">Explore SQL support <span aria-hidden="true">→</span></Link>
          <Link href="/docs/engine/architecture">Explore the architecture <span aria-hidden="true">→</span></Link>
        </div>
      </div>
      <div className="engine-product-specs" aria-label="Kaveon Engine characteristics">
        <div className="engine-product-spec">
          <span>SQL runtime</span>
          <strong>Native Rust engine</strong>
          <small>Parser · planner · optimizer</small>
        </div>
        <div className="engine-product-spec">
          <span>Execution</span>
          <strong>Distributed and vectorized</strong>
          <small>Arrow operators across workers</small>
        </div>
        <div className="engine-product-spec">
          <span>Storage</span>
          <strong>Read data in place</strong>
          <small>Parquet · Delta · Iceberg snapshots</small>
        </div>
      </div>
    </section>

    <section className="engine-product-section" aria-labelledby="engine-strengths-title">
      <div className="engine-section-heading">
        <div>
          <div className="engine-kicker">Why Kaveon Engine</div>
          <h2 id="engine-strengths-title">A complete path from SQL to result.</h2>
          <p>Language support, planning, distributed execution, and storage are documented as one Engine—with exact boundaries for each.</p>
        </div>
      </div>
      <div className="engine-strength-grid">
        {engineStrengths.map((item) => <article className="engine-strength-card" key={item.mark}>
          <span className="engine-strength-mark">{item.mark}</span>
          <h3>{item.title}</h3>
          <p>{item.description}</p>
          <Link href={item.href}>{item.link} <span aria-hidden="true">→</span></Link>
        </article>)}
      </div>
    </section>

    <section className="engine-product-section" aria-labelledby="engine-usecases-title">
      <div className="engine-section-heading">
        <div>
          <div className="engine-kicker">Workloads</div>
          <h2 id="engine-usecases-title">Where the Engine fits.</h2>
        </div>
      </div>
      <div className="engine-usecase-grid">
        {useCases.map((item) => <article className="engine-usecase" key={item.title}>
          <h3>{item.title}</h3>
          <p>{item.description}</p>
        </article>)}
      </div>
    </section>

    <section id="engine-features" aria-labelledby="engine-features-title">
      <div className="engine-section-heading engine-feature-heading">
        <div>
          <div className="engine-kicker">Technical documentation</div>
          <h2 id="engine-features-title">Explore Engine capabilities.</h2>
          <p>Detailed behavior, configuration, and qualification boundaries for each part of the Engine.</p>
        </div>
        <Link href="#engine-feature-list" className="engine-text-link">Browse capabilities <span aria-hidden="true">↓</span></Link>
      </div>

      {guides.map((group) => <section className="engine-feature-group" key={group.title} aria-label={group.title}>
        <h3 className="engine-feature-group-title">{group.title}</h3>
        <div className="engine-feature-grid" id={group.title === "SQL and planning" ? "engine-feature-list" : undefined}>
          {group.items.map((item) => <Link className="engine-feature-card" href={item.href} key={item.href}>
            <span className="engine-feature-label">{item.label}</span>
            <span className="engine-feature-title">{item.title}</span>
            <span className="engine-feature-description">{item.description}</span>
            <span className="engine-feature-arrow" aria-hidden="true">↗</span>
          </Link>)}
        </div>
      </section>)}
    </section>

    <p className="engine-reference-links">
      <Link href="/docs/engine/capabilities">Capabilities</Link>
      <span aria-hidden="true"> · </span>
      Reference: <Link href="/docs/engine/configuration">Configuration</Link>
      <span aria-hidden="true"> · </span>
      <Link href="/docs/engine/qualification">Qualification</Link>
    </p>

  </div>;
}
