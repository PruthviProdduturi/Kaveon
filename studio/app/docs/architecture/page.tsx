import { Callout, Code, Diagram, PageHeader, Pager } from "../../../components/docs/prose";

export const metadata = { title: "Architecture" };

export default function ArchitectureDocs() {
  return (
    <div className="docs-prose">
      <PageHeader eyebrow="Platform" title="Architecture" lead="Kaveon is one product with three connected pillars: Kaveon Studio, the deterministic Data Language Model, and the Rust analytical Engine. Together they provide the governed product surface, semantic intelligence, and distributed execution path for lake-backed statements." />

      <Callout type="note"><strong>Status vocabulary:</strong> Available means the capability is implemented and qualified in the declared local Docker scope. Cloud qualification is called out separately where it remains staged. Target means approved architecture that is not yet implemented.</Callout>

      <Diagram src="/docs/architecture/kaveon-platform-architecture.svg" alt="The Kaveon platform showing Studio, DLM context, distributed SQL, KaveonDB product state and lake storage" caption="Studio uses the platform API for dataset modeling, chat, SQL and dashboard authoring. The diagram shows where context is compiled, queries run and product records persist." />

      <h2>Runtime boundaries</h2>
      <table>
        <thead><tr><th>Component</th><th>Runtime</th><th>Maturity</th><th>Responsibility</th></tr></thead>
        <tbody>
          <tr><td><strong>Kaveon Studio</strong></td><td>Next.js 15 · React 19</td><td>Current</td><td>Ask, SQL Lab, semantic datasets, charts, dashboards, and administration.</td></tr>
          <tr><td><strong>Platform API + DLM</strong></td><td>FastAPI · Python</td><td>Current</td><td>Authenticated application services, deterministic question resolution, and the statements it hands the Engine.</td></tr>
          <tr><td><strong>Kaveon Engine</strong></td><td>Rust · Arrow · registered lake readers</td><td>Available · scope documented by feature</td><td>Native analytical catalog, SQL planning, distributed vectorized stages, Arrow IPC exchange, query telemetry, and bounded acceleration. KaveonDB product records are a separate authority.</td></tr>
        </tbody>
      </table>

      <h2>The request path</h2>
      <Code lang="text">{`Browser
  │ same-origin Auth.js session
  ▼
Kaveon Studio (local Docker, Linux VM or AKS)
  │ /api/kaveon/* proxy · authenticated identity headers
  ▼
Platform API + DLM (FastAPI)
  │
  ├─ Kaveon Engine ──► Delta tables in ADLS Gen2
  │                    cube cells and sketches, or a distributed scan
  └─ KaveonDB (kaveon.product.*) ──► the platform's own records`}</Code>
      <p>The browser does not send trusted identity headers directly. Studio derives identity from the server-side session and signs the proxy request with <code>KAVEON_PROXY_SECRET</code>. FastAPI can also validate configured provider-issued bearer tokens for direct API clients. Each query runs against one selected source; cross-source federation is not implemented.</p>

      <h2>How a statement executes</h2>
      <Code lang="text">{`Remote CLI or authenticated API bridge
  ▼
Coordinator: native catalog snapshot → SQL binding → optimizer → stage graph
  ▼
Versioned fragments → worker tasks → bounded Arrow IPC exchanges
  ▼
Workers read pinned lake ranges → coordinator collects root result`}</Code>
      <p>The Engine executes supported distributed scans, partial/final aggregates, Sort/TopN, and hash joins with bounded retry, cancellation, exchange cleanup, and configured spill paths. Statistics and precomputed aggregates can answer eligible queries without a full scan; they remain tied to the table source version. Storage format, provider, SQL shape, and deployment qualification are listed in the <a href="/docs/engine">Engine capability guides</a>. Registered external SQL sources use a separate passthrough path and are not joined by the Engine.</p>
      <Callout type="note">Use the Engine&apos;s configured authentication and TLS controls for remote access, and keep coordinator/worker endpoints on trusted networks. Local development modes are not production settings. See <a href="/docs/auth">Authentication and access</a> and <a href="/docs/engine/qualification">Engine qualification</a> for deployment-specific boundaries.</Callout>

      <h2>Data and control planes</h2>
      <ul>
        <li><strong>Control plane:</strong> datasets, charts, dashboards, roles, history, DLM artifacts and configuration, held as transactional rows in <code>kaveon.product.*</code> and written only through KaveonDB&rsquo;s transaction boundary.</li>
        <li><strong>Lake data plane:</strong> registered Parquet, Delta, and supported Iceberg snapshots read by Engine workers from local or configured object storage. This is where a query&rsquo;s rows come from.</li>
        <li><strong>Registered SQL data plane:</strong> a Fabric SQL, Azure SQL, PostgreSQL, MySQL or StarRocks source a tenant registers. One source per query; cross-source federation is not implemented.</li>
      </ul>

      <h2>Architectural invariants</h2>
      <ul>
        <li>Identity is established at a verified trust boundary; raw client identity headers are never authoritative.</li>
        <li>Optimization may read extra data but must never omit qualifying rows.</li>
        <li>DLM acceleration complements Engine performance; it is not a substitute for a fast compute path.</li>
        <li>Performance claims must name the data, hardware, version, cache state, concurrency, and date.</li>
        <li>Current and target behaviour remain visibly distinct in product documentation.</li>
      </ul>

      <Pager prev={{ href: "/docs/concepts", title: "Core Concepts" }} next={{ href: "/docs/api-reference", title: "API Reference" }} />
    </div>
  );
}
