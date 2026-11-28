import { Callout, PageHeader, Pager } from "../../../../components/docs/prose";

export const metadata = { title: "Engine Capabilities" };

export default function EngineCapabilitiesDocs() {
  return <div className="docs-prose">
    <PageHeader
      eyebrow="Engine"
      title="Engine capabilities"
      lead="What Kaveon Engine can do today, what has been tested on the current Work AKS image, and what is still coming soon."
    />

    <Callout type="note">
      <strong>Available means implemented within the boundary shown.</strong> Qualification belongs to an exact image,
      workload, storage configuration, and worker count. The latest Work AKS image is a candidate built from a dirty
      source tree; see <a href="/docs/engine/qualification">qualification evidence</a> before using these results as a release claim.
    </Callout>

    <h2>Available today</h2>
    <table>
      <thead><tr><th>Capability</th><th>What it does</th><th>Tested boundary</th></tr></thead>
      <tbody>
        <tr>
          <td>SQL and vectorized execution</td>
          <td>Plans supported read queries into columnar Arrow operators for filters, projections, joins, aggregates, windows, and set operations.</td>
          <td>86 of 86 pinned semantic cases matched exactly on the Work AKS candidate, including result types, values, and normalized errors.</td>
        </tr>
        <tr>
          <td>Distributed queries</td>
          <td>A coordinator plans and schedules fragments; workers scan and process data, then exchange bounded Arrow partitions.</td>
          <td>A live 504,000,000-row scan completed eight tasks across both Work AKS workers. One query is evidence of execution, not a performance guarantee.</td>
        </tr>
        <tr>
          <td>Lake reads</td>
          <td>Reads Parquet and supported Delta snapshots in place from local storage and ADLS Gen2. Read-only Iceberg snapshots and an S3 reader are implemented within documented format limits.</td>
          <td>Work AKS read a live ADLS table and scanned 504 million rows. S3 live-bucket behavior, identity rotation, and storage-fault recovery are not yet qualified.</td>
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
          <td>Verified in the current Work AKS deployment. Credential rotation, tenant isolation, and multi-coordinator operations remain open.</td>
        </tr>
        <tr>
          <td>Engine metadata</td>
          <td>Stores Engine catalog definitions and statistics in a coordinator-local SQLite/WAL catalog. KaveonDB separately stores Studio product records.</td>
          <td>Single-coordinator durability is implemented. Shared catalog consistency and failover across coordinators are not available.</td>
        </tr>
      </tbody>
    </table>

    <h2>Work AKS evidence</h2>
    <p>The candidate image returned <code>8446646720</code> for <code>SUM(actions)</code> after reading all 504,000,000 rows from 126 files. The scan read 494,294,351 remote bytes and finished in 21.142 seconds, with eight scan tasks spread across two workers. This is one correctness and execution observation; it is not a matched performance result or an SLO.</p>
    <p>The deployment used one coordinator and two workers. The full image identity, SQL fixture fingerprint, ADLS read result, and qualification limits are on the <a href="/docs/engine/qualification">qualification evidence page</a>.</p>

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

    <Pager prev={{ href: "/docs/engine", title: "Engine overview" }} next={{ href: "/docs/engine/qualification", title: "Qualification evidence" }} />
  </div>;
}
