import { Callout, PageHeader, Pager } from "../../../../components/docs/prose";

export const metadata = { title: "Engine Qualification" };

export default function EngineQualificationDocs() {
  return <div className="docs-prose">
    <PageHeader
      eyebrow="Engine"
      title="Qualification boundaries"
      lead="How to read Engine capability claims and what deployment-specific qualification must establish."
    />

    <Callout type="note">
      <strong>Qualification is tied to a release.</strong> A result applies only to the tested build, query corpus,
      storage path, identity configuration, and worker shape. It does not make untested features production-qualified.
      Per-run reports and deployment identifiers belong in the release record; the product docs explain the qualification boundary and where to find current evidence.
    </Callout>

    <h2>What qualification must cover</h2>
    <table><thead><tr><th>Area</th><th>Scope to qualify</th><th>What a passing result does not imply</th></tr></thead><tbody>
      <tr><td>SQL semantics</td><td>Supported syntax, types, values, errors, and client-visible result metadata.</td><td>Unlisted syntax or every possible combination of supported features.</td></tr>
      <tr><td>Distributed execution</td><td>Correctness and resource behavior for the query shapes, worker counts, and workload concurrency being offered.</td><td>Unmeasured cluster sizes, workload mixes, or latency targets.</td></tr>
      <tr><td>Storage and identity</td><td>Provider, format, credential path, authorization changes, and the read/write operations being offered.</td><td>Other providers, credential rotation, or storage-fault recovery.</td></tr>
      <tr><td>Operations</td><td>Restart, cancellation, worker loss, persistence, upgrade, backup, restore, and rollback scenarios in scope.</td><td>Failure modes that were not exercised or multi-coordinator guarantees.</td></tr>
    </tbody></table>

    <h2>How to compare engines</h2>
    <ol>
      <li><strong>Pin the inputs.</strong> Compare the same immutable data snapshot or byte-identical files, SQL and parameters, session settings, corpus revision, and reference-engine version.</li>
      <li><strong>Pass correctness first.</strong> Compare rows, column names and types, null behavior, and stable error identity for expected failures. A timing sample with a result or schema mismatch is invalid.</li>
      <li><strong>Match the execution envelope.</strong> Record coordinator and worker topology, effective CPU and memory, storage path, spill/exchange settings, and whether the query used distributed workers.</li>
      <li><strong>Separate cache states.</strong> Keep cold and warm results separate; disable the Engine result cache for execution comparisons or report cache hits as a separate behavior. Alternate run order and retain every sample.</li>
      <li><strong>Measure the user-visible work.</strong> Time through receipt of the final result page. Report repeated-run latency distributions; throughput tests must state concurrency, duration, completed-query denominator, and failures.</li>
      <li><strong>Include resource and reliability cost.</strong> Record CPU, memory, bytes read, exchange, spill, retries, failures, and cost basis where available. A faster result with changed output or materially different resources is not an unqualified win.</li>
    </ol>

    <h2>What we publish</h2>
    <p>Public results name the tested build and reference version, workload and input scope, exact-result/schema outcome, measured metric, and limitations. Raw per-run reports, logs, internal endpoints, account identifiers, and storage paths stay in the maintainer evidence store. A public summary should be detailed enough to explain what was proven without exposing every raw artifact.</p>

    <h2>What remains unqualified</h2>
    <ul>
      <li>Repeated matched performance results across cold and warm cache states, concurrency levels, and equivalent worker resources.</li>
      <li>Sustained mixed workloads, larger clusters, high-skew joins and aggregates, and disk-exhaustion recovery.</li>
      <li>Cloud identity rotation, authorization changes, storage faults, and recovery for every supported provider.</li>
      <li>Multi-coordinator catalog consistency, coordinator failover, backup/restore, and upgrade/rollback.</li>
      <li>Complete SQL compatibility across all supported syntax, type, function, and error combinations.</li>
    </ul>

    <Callout type="warn">
      The Engine is available within its documented feature boundaries. These checks do not justify a blanket claim
      of production readiness or that every workload is faster than another engine. Publish performance claims only
      for repeated, equivalent tests tied to an identified release.
    </Callout>

    <h2>Release records</h2>
    <p>For each release, keep the build identity, test procedures, results, and environment details in its internal
      qualification record. Publish a concise version and scope summary only when a claim needs substantiation.
      The <a href="/docs/engine/sql">SQL guide</a>, <a href="/docs/engine/storage">storage guide</a>, and
      <a href="/docs/engine/distributed">distributed runtime guide</a> define the behavior that the release checks should cover.</p>

    <Pager prev={{ href: "/docs/engine/capabilities", title: "Engine features" }} next={{ href: "/docs/engine/architecture", title: "Architecture" }} />
  </div>;
}
