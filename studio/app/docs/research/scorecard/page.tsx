import { Callout, PageHeader, Pager } from "../../../../components/docs/prose";

export const metadata = { title: "Engine qualification status" };

export default function EngineQualificationStatusDocs() {
  return <div className="docs-prose">
    <PageHeader
      eyebrow="Research"
      title="Engine qualification status"
      lead="A scoped view of historical local results, the latest deployed-image check, and the evidence still required for release claims."
    />
    <Callout type="warn">
      <strong>No overall performance win or Trino client-compatibility claim is established.</strong> The latest
      completed AKS client-contract run failed against the then-deployed Engine image. A replacement image must
      be deployed and the contract rerun before that boundary can change. Older local results remain useful only
      within their stated test scope.
    </Callout>

    <h2>Current evidence</h2>
    <table>
      <thead><tr><th>Area</th><th>Evidence and boundary</th><th>Next gate</th></tr></thead>
      <tbody>
        <tr>
          <td>SQL semantics</td>
          <td>Historical local evidence: 86 of 86 declared SQL/function differential cases matched Trino 483 for checked results, schema, and selected errors. This finite corpus does not establish complete SQL compatibility, deployed-image behavior, or release provenance.</td>
          <td>Expand type, coercion, NULL, overflow, error, and relational-shape combinations; bind the pass to a clean release artifact.</td>
        </tr>
        <tr>
          <td>Client results</td>
          <td>Two distinct results must not be conflated: the older local result-contract fixture passed 38 of 38 cases, while the latest AKS run of the stock Trino Python DB-API contract matched 0 of 40 cases on the then-deployed image (27 type-signature parsing failures, 7 HTTP 400 responses, and 6 HTTP 500 responses).</td>
          <td>Deploy the replacement image, rerun the 40-case contract, and fix any remaining wire, schema, and error-contract failures.</td>
        </tr>
        <tr>
          <td>504M-row grouped scan</td>
          <td>Historical local candidate: on the pinned Delta snapshot and matched 4-CPU/8-GiB containers, the result and schema matched. Three warm default-reader samples measured medians of 33.14 s for Kaveon and 2.60 s for Trino 483; an opt-in four-reader run measured 18.55 s vs 2.48 s. Both ran on the coordinator, not distributed workers, and the report records a dirty worktree. No current AKS performance comparison is established.</td>
          <td>Repeat randomized runs on a clean immutable build and the deployed AKS topology; verify workers execute the work before making a distributed-performance claim.</td>
        </tr>
        <tr>
          <td>Optimizer</td>
          <td>Projection and predicate pruning, source statistics, bounded join choices/reordering, and selected runtime filters are implemented. Coverage is query-shape dependent; broad adaptive planning is not established.</td>
          <td>Expand plan/result differential cases and measure each rewrite under matched conditions.</td>
        </tr>
        <tr>
          <td>Distributed reliability</td>
          <td>Selected local multi-worker execution, worker-loss retry, cancellation, and cleanup paths have been exercised. These do not prove coordinator HA or arbitrary storage/node fault recovery.</td>
          <td>Qualify skew, spill exhaustion, storage faults, coordinator restart, sustained mixed load, and upgrade/restore/rollback.</td>
        </tr>
        <tr>
          <td>Fabric Warehouse SQL</td>
          <td>No matched Fabric performance or complete transactional-workflow result is published here.</td>
          <td>Run a separate pinned-version comparison with an agreed SQL and transaction corpus and comparable service/resource conditions.</td>
        </tr>
      </tbody>
    </table>

    <h2>How to read this page</h2>
    <p>The SQL and performance figures are historical local candidate results; the client row includes a newer AKS result for a different, stock-driver contract. Raw reports, logs, credentials, and machine-specific details remain in the maintainer evidence store. A pass applies only to its named corpus, executable, and conditions. Read the <a href="/docs/engine/qualification">qualification protocol</a> before interpreting a comparison, and use the <a href="/docs/research/trino">Kaveon and Trino comparison</a> for architecture and the full set of open gates.</p>

    <h2>Claim boundary</h2>
    <p>Kaveon Engine is a distributed analytical SQL engine with a documented, bounded feature surface. Current evidence does not support a general claim that Kaveon is faster than, or a drop-in replacement for, Trino. Fabric Warehouse requires its own separate qualification.</p>

    <h2>Full comparison</h2>
    <p>See <a href="https://github.com/PruthviProdduturi/Kaveon/blob/dev/docs/research/kaveon-vs-trino.md">Kaveon Engine and Trino: comparison scope</a> for detailed boundaries, current measurements, and release gates.</p>
    <Pager prev={{ href: "/docs/research/htap-platforms", title: "Kaveon vs HTAP platforms" }} />
  </div>;
}
