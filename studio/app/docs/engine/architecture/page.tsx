import { Callout, Code, PageHeader, Pager } from "../../../../components/docs/prose";

export const metadata = { title: "Engine Architecture" };
export default function EngineArchitectureDocs() { return <div className="docs-prose">
  <PageHeader eyebrow="Engine" title="Architecture and startup" lead="The coordinator plans and schedules; workers execute validated vectorized fragments and exchange Arrow partitions." />
  <Code lang="text">{`Client → coordinator: catalog → SQL → optimizer → stage DAG
Coordinator → workers: authenticated executable fragments
Workers → workers: bounded Arrow IPC exchange
Workers → coordinator: measured root results and task telemetry`}</Code>
  <h2>Runtime responsibilities</h2><p>The coordinator owns catalog resolution, planning, stage construction, assignment, retry, cancellation, and root-result collection. Workers advertise routable endpoints, validate versioned executable fragments, scan deterministic partitions, run physical operators, and publish exchange outputs.</p>
  <h2>Crates</h2><p><code>core</code> defines contracts; <code>storage</code> reads lake data; <code>exec</code> runs operators; <code>sql</code> and <code>optim</code> plan; <code>catalog</code> persists metadata; <code>server</code> coordinates workers; <code>cli</code> is the remote client.</p>
  <Callout type="note">When configured, Studio and the API send analytical statements to the Engine through the authenticated API bridge. The Engine catalog is coordinator-local SQLite/WAL metadata; KaveonDB product records are a separate authority. Credential rotation, tenant isolation, multi-coordinator consistency, and cloud recovery require deployment-specific qualification. Results are materialized inline unless the client requests paged delivery.</Callout>
  <Pager prev={{ href: "/docs/engine", title: "Kaveon Engine" }} next={{ href: "/docs/engine/sql", title: "Engine SQL" }} />
</div>; }
