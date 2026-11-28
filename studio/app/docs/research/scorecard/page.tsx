import { Callout, PageHeader, Pager } from "../../../../components/docs/prose";

export const metadata = { title: "Engine qualification status" };

export default function EngineQualificationStatusDocs() {
  return <div className="docs-prose">
    <PageHeader
      eyebrow="Research"
      title="Engine qualification status"
      lead="A scoped view of what Kaveon Engine has demonstrated locally and what still needs release-level evidence."
    />
    <Callout type="warn">
      <strong>No overall performance win is established.</strong> These local results are not release qualification.
      The SQL/client reports identify the tested executable but do not attest clean source provenance; the 504M
      performance report explicitly records a dirty worktree.
    </Callout>

    <h2>Current evidence</h2>
    <table>
      <thead><tr><th>Area</th><th>Evidence and boundary</th><th>Next gate</th></tr></thead>
      <tbody>
        <tr>
          <td>SQL semantics</td>
          <td>86 of 86 declared SQL/function differential cases matched local Trino 483, including checked results, schema, and selected errors. The finite corpus does not establish complete SQL compatibility or release provenance.</td>
          <td>Expand type, coercion, NULL, overflow, error, and relational-shape combinations; bind the pass to a clean release artifact.</td>
        </tr>
        <tr>
          <td>Client results</td>
          <td>38 of 38 declared Trino Python client result-contract cases matched. This does not establish full client-protocol or driver compatibility, or release provenance.</td>
          <td>Broaden protocol lifecycle, paging, cancellation, authentication, and error-contract coverage.</td>
        </tr>
        <tr>
          <td>504M-row grouped scan</td>
          <td>On the same pinned Delta snapshot, immutable Engine image, and matched 4-CPU/8-GiB containers, the exact result and schema matched. With the new 32 KiB local read buffer, three warm samples at the default one-reader setting had medians of 33.14 s for Kaveon and 2.60 s for Trino 483. An opt-in four-reader run measured 18.55 s vs 2.48 s. Both ran on the coordinator with no distributed stages. These local runs are filesystem-cache sensitive and from a dirty source tree.</td>
          <td>Repeat randomized default/four-reader runs on a clean immutable build; improve the full-scan path and separately prove worker-scale behavior.</td>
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
    <p>These numbers summarize local candidate runs; raw per-run reports, logs, and machine-specific details remain in the maintainer evidence store. A pass applies only to the named corpus and conditions. Read the <a href="/docs/engine/qualification">qualification protocol</a> before interpreting a comparison, and use the <a href="/docs/research/trino">Kaveon and Trino comparison</a> for architecture and the full set of open gates.</p>

    <h2>Claim boundary</h2>
    <p>Kaveon Engine is a distributed analytical SQL engine with a documented, bounded feature surface. Current evidence does not support a general claim that Kaveon is faster than, or a drop-in replacement for, Trino. Fabric Warehouse requires its own separate qualification.</p>

    <h2>Full comparison</h2>
    <p>See <a href="https://github.com/PruthviProdduturi/Kaveon/blob/dev/docs/research/kaveon-vs-trino.md">Kaveon Engine and Trino: comparison scope</a> for detailed boundaries, current measurements, and release gates.</p>
    <Pager prev={{ href: "/docs/research/htap-platforms", title: "Kaveon vs HTAP platforms" }} />
  </div>;
}
