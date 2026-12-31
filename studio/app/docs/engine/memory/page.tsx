import { Callout, Code, PageHeader, Pager } from "../../../../components/docs/prose";

export const metadata = { title: "Memory and resource controls" };

export default function EngineMemoryDocs() {
  return <div className="docs-prose">
    <PageHeader
      eyebrow="Kaveon Engine"
      title="Memory and resource controls"
      lead="How the coordinator and workers admit work, account for operator state, and use bounded spill paths when supported operators exceed their in-memory budget."
    />

    <Callout type="note"><strong>Budgets are not a process-RSS guarantee.</strong> Reservations cover the Engine allocations that participate in the query memory pool. Runtime, decoder, allocator, and other process memory still need headroom under the container or host limit.</Callout>

    <h2>Three controls, three purposes</h2>
    <div className="engine-table-scroll"><table><thead><tr><th>Control</th><th>What it governs</th><th>When it acts</th></tr></thead><tbody>
      <tr><td>Admission</td><td>The total reserved memory allowed for active query pools on one coordinator or worker, plus the bounded queue of arrivals.</td><td>Before work begins or when a task reaches a worker. A full queue or expired wait is refused rather than admitted over budget.</td></tr>
      <tr><td>Query or task budget</td><td>The memory pool an individual statement or worker task can reserve. An explicit request is capped by the configured query/task ceiling.</td><td>As operators reserve retained state. A refusal fails closed; it does not promise the process has no other memory use.</td></tr>
      <tr><td>Spill</td><td>Disk-backed partitions or sorted runs for the aggregate, join, sort, and TopN paths that implement spill.</td><td>When a supported operator crosses its adaptive in-memory threshold and a spill root and quota are configured.</td></tr>
    </tbody></table></div>

    <h2>What is accounted</h2>
    <p>Operators that participate in the pool reserve memory before retaining or growing their state. Reservations are returned when batches, partitions, and query-scoped resources are released. Admission is applied independently at the coordinator and each worker, so the node budget is not a cluster-wide memory pool.</p>
    <p>Execution details and task metrics expose selected reservation, spill, and operator counters. They are useful for explaining a run, but they are not a substitute for container memory telemetry or a guarantee that every third-party allocation is charged to the query pool.</p>

    <h2>Spill behavior and limits</h2>
    <ul>
      <li>Supported hash aggregates, joins, sort, and TopN can spill when configured with a writable spill directory and sufficient quota.</li>
      <li>Partitioned operators process bounded partitions and fail closed when safety limits, including the configured spill budget or recursion bound, are reached.</li>
      <li>Spill is node-local. Capacity, cleanup, and failure behavior depend on the mounted disk and deployment lifecycle.</li>
      <li>Not every plan shape or operator has a spill implementation. Confirm the physical plan and run record for the query in question.</li>
    </ul>

    <h2>Configure the envelope</h2>
    <Code lang="toml">{`[memory]
admission_limit_bytes = 4294967296
query_limit_bytes = 536870912
default_query_limit_bytes = 536870912
admission_queue = 64
admission_wait_seconds = 60

[spill]
root = "/tmp/spill"
bytes = 10737418240`}</Code>
    <p>These values illustrate the configuration shape; they are not a recommended production profile. Defaults and chart overrides can differ. Read the <a href="/docs/engine/configuration">Configuration guide</a> and the <a href="https://github.com/PruthviProdduturi/Kaveon/blob/dev/docs/engine/settings.md">complete settings inventory</a>, then inspect the rendered deployment values and effective process environment before changing a live installation.</p>

    <h2 id="scan-admission">Why scan tasks can run one at a time</h2>
    <p>Compare tasks in the same scan stage on the same worker. If one task waits about as long as another takes to finish, check <code>admission_wait_us</code> before adding partitions. The worker reserves the task budget up front, even when the scan uses little memory.</p>
    <p>For example, a worker with 2 GiB available for admission can admit only one task requesting 1.25 GiB. With 768 MiB per task it can admit two, assuming no other reservations. CPU availability and scheduling still determine how much work overlaps.</p>
    <p>Test a smaller default budget on representative scans and memory-intensive joins. Keep the same worker count and scan partitions. Compare cold and warm latency, throughput, spill bytes and failed requests. A smaller budget can reduce queueing while increasing spills or causing larger queries to fail.</p>

    <h2>Operational checks</h2>
    <ol>
      <li>Set the process/container limit first and reserve headroom for memory outside query accounting.</li>
      <li>Keep the admission limit below the effective process budget; size coordinator and workers independently.</li>
      <li>Place spill on a writable volume with enough capacity for the expected concurrent workload, and set both per-query and per-node limits deliberately.</li>
      <li>Use query and task metrics to identify which operator consumed memory or spilled. Compare with node-level memory and disk metrics.</li>
      <li>Exercise skew, cancellation, worker loss, disk-full behavior, and cleanup on the target deployment before relying on those conditions.</li>
    </ol>
    <Callout type="warn">A query that succeeds on a roomy local machine does not establish a safe memory envelope for a smaller container or concurrent production workload. Qualification must use the target worker count, resource limits, spill volume, and failure conditions.</Callout>

    <p>See <a href="/docs/engine/distributed">Distributed runtime</a> for task and exchange ownership, <a href="/docs/engine/optimizer">Query optimization</a> for plan shapes that influence memory use, and <a href="/docs/engine/qualification">Qualification</a> for workload evidence.</p>
    <Pager prev={{ href: "/docs/engine/storage", title: "Storage and catalogs" }} next={{ href: "/docs/engine/configuration", title: "Configuration" }} />
  </div>;
}
