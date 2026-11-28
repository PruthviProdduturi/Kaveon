import { Callout, Code, Diagram, PageHeader } from "../../../components/docs/prose";

export const metadata = { title: "Kaveon Engine" };

export default function EngineDocs() {
  return <div className="docs-prose">
    <PageHeader
      eyebrow="Engine"
      title="Kaveon Engine"
      lead="A distributed, vectorized SQL engine in Rust. It plans queries, reads lake data in place, and executes Arrow workloads across a coordinator and workers."
    />

    <Callout type="note">
      <strong>Available capabilities are bounded by the documented scope.</strong> This guide describes the Engine
      architecture, supported query and storage paths, operational controls, and known limits. Release qualification
      is tied to a specific build and is tracked separately from this product manual.
    </Callout>

    <Diagram
      src="/docs/architecture/kaveon-engine-pipeline.svg"
      alt="Kaveon Engine coordinator plans work for distributed workers, which scan lake files and exchange Arrow data"
      caption="The coordinator resolves a pinned table snapshot and schedules work. Workers scan and process Arrow batches; exchanges move bounded partitions between stages."
    />

    <h2>Explore the Engine</h2>
    <p>These chapters make up the Engine guide. Installation, CLI, security, and API references are shared across Kaveon and linked here where they apply.</p>

    <h3>Understand the Engine</h3>
    <ul>
      <li><a href="/docs/engine/capabilities">Capabilities</a> — implemented behavior, boundaries, and work still ahead.</li>
      <li><a href="/docs/engine/architecture">Architecture</a> — coordinator, workers, query lifecycle, and service boundaries.</li>
      <li><a href="/docs/engine/qualification">Qualification</a> — how to interpret test and release evidence.</li>
    </ul>

    <h3>Write and optimize queries</h3>
    <ul>
      <li><a href="/docs/engine/sql">SQL and execution</a> — query shapes, result behavior, and execution paths.</li>
      <li><a href="/docs/sql-compatibility">SQL compatibility reference</a> — supported statements, types, functions, and explicit gaps.</li>
      <li><a href="/docs/engine/optimizer">Query optimization</a> — pushdown, statistics, join planning, and plan inspection.</li>
    </ul>

    <h3>Understand data and runtime</h3>
    <ul>
      <li><a href="/docs/engine/storage">Storage and catalogs</a> — formats, snapshots, catalog metadata, and file layout.</li>
      <li><a href="/docs/engine/distributed">Distributed runtime</a> — stages, exchanges, retries, cancellation, and task execution.</li>
      <li><a href="/docs/memory">Memory management</a> — admission, reservations, spill, and resource boundaries.</li>
      <li><a href="/docs/engine/configuration">Configuration</a> — Engine settings for storage, memory, spill, exchange, and caching.</li>
    </ul>

    <h3>Deploy and integrate</h3>
    <ul>
      <li><a href="/docs/installation">Deploy Kaveon</a> and <a href="/docs/deployment">deployment topology</a> — install options and service placement.</li>
      <li><a href="/docs/cli">Kaveon CLI</a> — install, connect, query, inspect, and automate.</li>
      <li><a href="/docs/api-reference">API reference</a> — integrate clients with Studio and Engine endpoints.</li>
      <li><a href="/docs/auth">Authentication and access</a> — identity, roles, and visibility boundaries.</li>
      <li><a href="/docs/operations">Operations</a> and <a href="/docs/releases">releases</a> — operate, upgrade, and understand release scope.</li>
    </ul>

    <h2>Run locally</h2>
    <p>Use Docker Compose for a coordinator and workers, or install the CLI for embedded local mode.</p>
    <Code lang="bash">{`# Start the documented local Engine stack
docker compose up -d --build

# Connect the CLI to the coordinator
kaveon --server http://localhost:8081

# Or use embedded local mode
kaveon --local --data-dir ./data`}</Code>
    <p>See <a href="/docs/quickstart">Quickstart</a> for a runnable setup and <a href="/docs/installation">Deploy Kaveon</a> for deployment options.</p>
  </div>;
}
