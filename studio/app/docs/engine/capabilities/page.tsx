import { Callout, PageHeader, Pager } from "../../../../components/docs/prose";

export const metadata = { title: "Engine Capabilities" };

export default function EngineCapabilitiesDocs() {
  return <div className="docs-prose">
    <PageHeader
      eyebrow="Engine"
      title="Engine capabilities"
      lead="What Kaveon Engine supports today, the boundaries that have been tested, and the work still ahead."
    />

    <Callout type="note">
      <strong>Available means implemented within the boundary shown.</strong> Deployment qualification depends on the build, workload, storage configuration, and worker shape. This page describes the supported product surface; per-run reports and deployment identifiers belong in release records. See <a href="/docs/engine/qualification">qualification boundaries</a> for how to interpret those limits.
    </Callout>

    <h2>Available today</h2>
    <table>
      <thead><tr><th>Capability</th><th>What it does</th><th>Tested boundary</th></tr></thead>
      <tbody>
        <tr>
          <td>SQL and vectorized execution</td>
          <td>Plans supported read queries into columnar Arrow operators for filters, projections, joins, aggregates, windows, and set operations.</td>
          <td>Supported SQL forms are listed in the compatibility reference. Cloud behavior and broad combinations remain separately qualified.</td>
        </tr>
        <tr>
          <td>Distributed queries</td>
          <td>A coordinator plans and schedules fragments; workers scan and process data, then exchange bounded Arrow partitions.</td>
          <td>Supported query plans can execute across workers. Cluster scale, sustained mixed workloads, and performance targets require workload-specific qualification.</td>
        </tr>
        <tr>
          <td>Lake reads</td>
          <td>Reads Parquet and supported Delta snapshots in place from local storage and ADLS Gen2. Read-only Iceberg snapshots and an S3 reader are implemented within documented format limits.</td>
          <td>Provider and format support is bounded by the storage matrix. Live-provider behavior, identity rotation, and fault recovery require deployment-specific qualification.</td>
        </tr>
        <tr>
          <td>Query optimization</td>
          <td>Uses available statistics, projection and predicate pushdown, file and row-group pruning, result caching, and selected runtime filters.</td>
          <td>Optimization depends on query shape and metadata. Broad adaptive planning and repeatable performance targets remain in progress.</td>
        </tr>
        <tr>
          <td>Memory and recovery controls</td>
          <td>Applies admission and memory limits, cancellation, worker retry, and configured spill limits.</td>
          <td>Limits are enforced and selected recovery shapes are tested. Skew, disk exhaustion, prolonged mixed load, and cloud-node failures need broader qualification.</td>
        </tr>
        <tr>
          <td>Identity and operations</td>
          <td>Provides authenticated roles, TLS, health and readiness, query state, task details, metrics, and a remote CLI.</td>
          <td>Core identity and transport mechanisms are implemented. Credential rotation, tenant isolation, and multi-coordinator operations remain open qualification areas.</td>
        </tr>
        <tr>
          <td>Engine metadata</td>
          <td>Stores Engine catalog definitions and statistics in a coordinator-local SQLite/WAL catalog. KaveonDB separately stores Studio product records.</td>
          <td>Single-coordinator durability is implemented. Shared catalog consistency and failover across coordinators are not available.</td>
        </tr>
      </tbody>
    </table>

    <h2>Qualification</h2>
    <p>Capability availability describes the implementation boundary. It does not guarantee a workload&apos;s latency, scale, or fault behavior. Use the deployment&apos;s pinned release qualification for those claims; the public manual focuses on supported behavior and limits. See <a href="/docs/engine/qualification">qualification boundaries</a>.</p>

    <h2>Coming soon</h2>
    <ul>
      <li>Broader SQL and function coverage across more type, null, and error combinations.</li>
      <li>More complete cost-based and adaptive planning across joins, filters, and runtime data.</li>
      <li>Streaming exchange directly into consumers without first spooling the full payload.</li>
      <li>Consistent, recoverable Engine catalog metadata across multiple coordinators.</li>
      <li>Cloud fault recovery, sustained mixed-workload qualification, and published performance targets.</li>
      <li>Live S3 and broader Iceberg deployment qualification.</li>
    </ul>

    <Callout type="warn">
      Kaveon Engine is the distributed analytical SQL runtime. Transactional Studio product records are handled by
      KaveonDB; the Engine catalog is separate and does not provide general table-changing SQL.
    </Callout>

    <Pager prev={{ href: "/docs/engine", title: "Engine overview" }} next={{ href: "/docs/engine/qualification", title: "Qualification boundaries" }} />
  </div>;
}
