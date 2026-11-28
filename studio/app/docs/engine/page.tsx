import { Callout, Code, Diagram, PageHeader, Pager } from "../../../components/docs/prose";

export const metadata = { title: "Kaveon Engine" };

export default function EngineDocs() {
  return <div className="docs-prose">
    <PageHeader
      eyebrow="Engine"
      title="Kaveon Engine"
      lead="A distributed, vectorized SQL engine in Rust. It plans queries, reads lake data in place, and executes Arrow workloads across a coordinator and workers."
    />

    <Callout type="note">
      <strong>Availability and qualification are separate.</strong> Kaveon Engine is available for local Docker
      and self-hosted deployments within the documented feature boundaries. The latest qualification snapshot
      includes a Work AKS candidate image and a two-worker cloud run. Its evidence is tied to that immutable image;
      it does not establish a production service-level objective or qualify every cloud failure mode.
    </Callout>

    <Diagram
      src="/docs/architecture/kaveon-engine-pipeline.svg"
      alt="Kaveon Engine coordinator plans work for distributed workers, which scan lake files and exchange Arrow data"
      caption="The coordinator resolves a pinned table snapshot and schedules work. Workers scan and process Arrow batches; exchanges move bounded partitions between stages."
    />

    <h2>Engine capabilities</h2>
    <p>Available means the capability is implemented within the stated boundary. Evidence is version-specific; the qualification page identifies the exact published image and tests.</p>
    <table>
      <thead><tr><th>Capability</th><th>Status</th><th>What is available and tested</th></tr></thead>
      <tbody>
        <tr><td>SQL queries</td><td>Available within documented scope</td><td>Read-only SQL, supported functions, joins, aggregates, windows, and set operations. The pinned 86-case compatibility suite matched exactly on the qualified Work AKS image; unsupported forms fail explicitly.</td></tr>
        <tr><td>Distributed execution</td><td>Available within tested shapes</td><td>A coordinator plans work for workers; Arrow batches move between stages. Work AKS evidence includes an eight-task scan across two workers, plus local cancellation and injected worker-loss checks.</td></tr>
        <tr><td>Lake data</td><td>Available with format limits</td><td>Parquet and Delta on local storage and ADLS Gen2; read-only Iceberg for documented snapshots. A live Work AKS query read the personal ADLS lake. S3 reader support exists, but live-bucket behavior is not qualified.</td></tr>
        <tr><td>Query optimization</td><td>Available within tested shapes</td><td>Statistics, partition and file pruning, projection pushdown, result caching, and selected runtime filters. Optimization behavior depends on query shape and available metadata.</td></tr>
        <tr><td>Memory and recovery</td><td>Available with limits</td><td>Admission control, query memory accounting, cancellation, worker retry, and configured spill paths. Skew, disk exhaustion, cloud faults, and sustained mixed load need broader qualification.</td></tr>
        <tr><td>Identity and operations</td><td>Available; deployment-specific qualification applies</td><td>Authenticated roles, TLS, catalog access, health, query history, metrics, and the Kaveon CLI. Cloud identity rotation and recovery require tests in the target environment.</td></tr>
        <tr><td>Engine metadata</td><td>Single-coordinator scope</td><td>Engine catalog metadata uses SQLite/WAL on the coordinator. Kaveon product records use KaveonDB; active-active metadata across coordinators is not available.</td></tr>
      </tbody>
    </table>

    <h2>Qualification snapshot</h2>
    <p>The November 28, 2026 Work AKS candidate-image run matched all 86 cases in the pinned SQL compatibility suite. On that same image, a live ADLS query returned the 504-million-row workload’s action total in 21.142 seconds; its scan stage completed eight tasks across both workers. These are bounded correctness and execution observations, not a matched performance comparison or a production SLO. The image digest and test boundaries are recorded on the qualification page.</p>
    <ul>
      <li><a href="/docs/engine/qualification">Qualification details and release boundaries</a></li>
    </ul>

    <h2>Coming soon</h2>
    <p>“Coming soon” includes capabilities still being built and existing capabilities that need broader qualification before a wider deployment claim.</p>
    <h3>Capability work</h3>
    <ul>
      <li>Broader SQL and function compatibility, including uncommon type, null, and error combinations.</li>
      <li>Cost-based and adaptive planning across more query shapes; runtime filtering already supports a limited set of joins and scans.</li>
      <li>Streaming exchange data directly into consumers instead of first buffering the complete payload.</li>
      <li>Consistent, recoverable catalog metadata across multiple coordinators.</li>
    </ul>
    <h3>Qualification work</h3>
    <ul>
      <li>Distributed spill and recovery under skew, disk pressure, worker loss, and sustained mixed workloads.</li>
      <li>Cloud storage identity, access, and recovery for each provider; S3 live-bucket behavior remains unqualified.</li>
      <li>Production backup, restore, rolling upgrade, and rollback procedures.</li>
    </ul>

    <h2>Run locally</h2>
    <p>Use the Docker quickstart for a coordinator and workers, or install the CLI for a local data directory.</p>
    <Code lang="bash">{`# Start the documented local Engine stack
docker compose up -d --build

# Connect the CLI to the coordinator
kaveon --server http://localhost:8081

# Or use the embedded local mode
kaveon --local --data-dir ./data`}</Code>
    <p>See <a href="/docs/quickstart">Quickstart</a> for a runnable setup and <a href="/docs/installation">Installation</a> for deployment options.</p>

    <h2>Explore the manual</h2>
    <ul>
      <li><a href="/docs/engine/architecture">Architecture</a> — coordinator, workers, and service boundaries.</li>
      <li><a href="/docs/engine/sql">SQL and execution</a> — supported scope and explicit limits.</li>
      <li><a href="/docs/engine/distributed">Distributed runtime</a> — stages, exchange, admission, and recovery.</li>
      <li><a href="/docs/engine/storage">Storage and catalogs</a> — formats, snapshot behavior, and metadata.</li>
      <li><a href="/docs/engine/qualification">Qualification evidence</a> — tested scope and release limits.</li>
      <li><a href="/docs/memory">Memory management</a> — accounting, admission, and spill behavior.</li>
      <li><a href="/docs/cli">Kaveon CLI</a> — install, connect, query, and automate from the terminal.</li>
    </ul>
    <Pager prev={{ href: "/docs/freshness", title: "Freshness Algorithm" }} next={{ href: "/docs/engine/architecture", title: "Engine Architecture" }} />
  </div>;
}
