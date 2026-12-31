import { Callout, PageHeader, Pager } from "../../../../components/docs/prose";

export const metadata = { title: "Distributed Runtime" };

export default function DistributedRuntimeDocs() { return <div className="docs-prose">
  <PageHeader eyebrow="Kaveon Engine" title="Distributed runtime" lead="Kaveon Engine divides supported queries into stages, executes fragments on workers, and moves bounded Arrow partitions between them." />

  <h2>Available execution shapes</h2>
  <div className="engine-table-scroll"><table><thead><tr><th>Shape</th><th>Current behavior</th><th>Boundary</th></tr></thead><tbody>
    <tr><td>Scan, filter, project</td><td>Parallel scans with projection, predicate pushdown, deterministic splits, and row-group/file pruning where metadata permits.</td><td>Pruning depends on predicate form and file metadata; storage-provider faults and large-cluster behavior require separate qualification.</td></tr>
    <tr><td>Aggregates and distinct</td><td>Workers build partial states; final stages merge exact supported states. High-cardinality paths can partition or spill within configured limits.</td><td>Skew, disk exhaustion, and prolonged resource pressure are outside the documented guarantee.</td></tr>
    <tr><td>Joins</td><td>Supported joins use hash repartition or bounded broadcast plans. Join type and predicates determine which plans are valid.</td><td>Join distribution is shape- and statistics-dependent; skew and sustained mixed load require separate qualification.</td></tr>
    <tr><td>Sort and TopN</td><td>Partial and final operators reduce data before global ordering; bounded external runs are available when spill is configured.</td><td>Spill depends on available disk and configured quotas; disk faults and exhaustion need separate qualification.</td></tr>
    <tr><td>Windows and set operations</td><td>Supported partitions and set shapes are planned across stages where the planner can preserve their semantics.</td><td>Only documented combinations are available; mixed-key and fully parallel window shapes remain bounded.</td></tr>
  </tbody></table></div>

  <h2>Query flow</h2>
  <p>The coordinator resolves a pinned catalog snapshot and builds a validated stage graph. Workers execute fragments against those immutable inputs. Exchanges partition Arrow batches by join or grouping keys; a final stage merges results when global ordering or aggregation requires it. A bounded broadcast plan is used only when the build side fits its memory contract.</p>

  <h2>Exchange and recovery</h2>
  <p>Exchange envelopes identify query, stage, attempt, and partition. Stores enforce byte and count limits, reject stale attempts, and use idempotent writes. Cancellation propagates through active work, retry can re-run affected stages after worker loss, and terminal cleanup releases query state. The receiver writes incoming bytes to a replayable spool. Once the Arrow schema arrives, it can decode batches while the download continues. A retry can read the same spool from the beginning.</p>
  <h2>How much data moved?</h2>
  <p>Compare <code>exchange_output_bytes</code> on producer tasks with <code>exchange_input_bytes</code> on consumer tasks. Both count encoded Arrow IPC bytes and exclude HTTP headers. A consumer reports bytes received by task completion. Reading its local spool again does not increase that count.</p>
  <p>Expect equal totals only when every output is fetched once and read in full. Check for early exits, repeated fetches and missing task records before investigating a mismatch.</p>
  <p>For transfer-heavy queries, try <code>KAVEON_EXCHANGE_COMPRESSION=lz4</code> on all nodes. Compare CPU time, payload size and elapsed time against the uncompressed default using the same data and query plan.</p>
  <Callout type="note">Worker-loss retry and cancellation are bounded runtime behaviors. They do not establish recovery from cloud disk failure, sustained node loss, rolling upgrades, or multi-coordinator failure.</Callout>

  <h2>Memory and admission</h2>
  <p>Statements and tasks pass through bounded admission queues. Query and operator reservations fail closed against configured budgets; supported aggregates, joins, sorting, and TopN can spill when a spill root is configured. Spill limits and cleanup are implemented, while worst-case skew, disk exhaustion, and hard process-RSS guarantees require broader qualification.</p>

  <h2>Coming soon</h2>
  <ul>
    <li>Broader cost-based join ordering, cardinality estimates, and adaptive choices while a query runs.</li>
    <li>Extend the existing runtime-filter path across more join and scan shapes.</li>
    <li>Qualify end-to-end backpressure with slow consumers and sustained multi-worker traffic.</li>
    <li>Durable cross-coordinator metadata consistency and recovery.</li>
    <li>Qualify spill and recovery under sustained mixed workloads, skew, disk faults, and cloud-scale conditions.</li>
  </ul>

  <Callout type="warn">A distributed operator is not automatically a production-scale capability. Scale and reliability claims must name the workload shape, resource envelope, storage path, and failure conditions that were qualified.</Callout>
  <Pager prev={{ href: "/docs/engine/optimizer", title: "Query optimization" }} next={{ href: "/docs/engine/caching", title: "Result caching" }} />
</div>; }
