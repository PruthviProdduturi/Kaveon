import { Callout, PageHeader, Pager } from "../../../../components/docs/prose";

export const metadata = { title: "Kaveon vs Trino" };

export default function KaveonVsTrinoDocs() {
  return <div className="docs-prose">
    <PageHeader eyebrow="Research" title="Kaveon vs Trino" lead="An evidence-bounded comparison of Kaveon&rsquo;s Engine with Trino, including the current measured limits and the proof still required." />
    <Callout type="warn"><strong>No general performance win is established.</strong> A local 504M-row grouped-scan comparison is exact but materially slower in Kaveon coordinator mode. Results from one query shape do not rank either engine overall.</Callout>

    <h2>The essential difference</h2>
    <p>Trino is a production-mature distributed SQL federation engine. Kaveon is building one data-intelligence product in which a Rust analytical Engine, deterministic Data Language Model, and BI Studio share a contract. The overlap is distributed analytical SQL; the product boundaries are not the same.</p>

    <table><thead><tr><th>Dimension</th><th>Kaveon</th><th>Trino</th></tr></thead><tbody>
      <tr><td>Core runtime</td><td>Rust and Arrow <code>RecordBatch</code></td><td>JVM coordinator and workers</td></tr>
      <tr><td>Product boundary</td><td>Engine + DLM + Studio</td><td>Distributed SQL engine</td></tr>
      <tr><td>Catalog</td><td>Native single-coordinator durable catalog; adapters are targets</td><td>Connector catalogs and established external integrations</td></tr>
      <tr><td>Distributed execution</td><td>Coordinator/worker stages and exchanges, with selected worker retry and cancellation paths tested locally; scale and failure claims remain workload-specific</td><td>Mature stages, tasks, drivers, splits, exchanges, and scheduling</td></tr>
      <tr><td>Optimization</td><td>Projection and predicate pruning, source statistics, bounded cost-based join choices/reordering, and selected runtime filters; query-shape coverage is limited</td><td>Broad optimizer and connector pushdown capabilities with behavior dependent on statistics, connectors, and configuration</td></tr>
      <tr><td>SQL coverage</td><td>Historical local evidence: 86 declared differential cases passed against Trino 483; this does not establish deployed-image or complete SQL compatibility</td><td>Substantially broader mature SQL surface and reference documentation</td></tr>
      <tr><td>Client compatibility</td><td>Latest completed AKS stock Trino Python DB-API contract run: 0/40 exact on the then-deployed image; a separate historical local result-contract fixture passed 38/38</td><td>HTTP client protocol, CLI, JDBC, and a broad client ecosystem</td></tr>
      <tr><td>Language intelligence</td><td>Deterministic DLM above Engine</td><td>Outside the engine boundary</td></tr>
    </tbody></table>

    <h2>Current measured boundary</h2>
    <p>The latest completed AKS client-contract run used the then-deployed Engine image and failed all 40 exact stock Trino Python DB-API cases: 27 type-signature parsing failures, 7 HTTP 400 responses, and 6 HTTP 500 responses. A replacement image has been published; its AKS deployment and contract rerun are pending. Until that gate passes, the deployed client boundary is not qualified. This result is separate from the older local 38-case result-contract fixture.</p>
    <p>Historical local performance candidate: on the same pinned 504M-row Delta snapshot and matched 4-CPU/8-GiB containers, the exact grouped-sum result and schema matched. Three warm default-reader samples measured medians of 33.14 seconds for Kaveon and 2.60 seconds for Trino 483; an opt-in four-reader run measured 18.55 seconds for Kaveon and 2.48 seconds for Trino. Both ran on the coordinator with no distributed stages. The runs are filesystem-cache sensitive and came from a dirty source tree; they are not release claims or a distributed-scale comparison. No current AKS performance comparison is established.</p>

    <h2>What Kaveon must still prove</h2>
    <ul>
      <li>Pass the AKS stock-client contract on the replacement image, then broaden SQL/client semantics across type combinations, nulls, errors, and complete result-delivery behavior.</li>
      <li>Repeat default and four-reader 504M runs in randomized order on a clean immutable build, then improve the grouped scan and qualify distributed execution separately.</li>
      <li>Matched multi-worker scaling, skewed joins and aggregates, spill limits, and sustained mixed workloads.</li>
      <li>Coordinator, worker, storage, restart, upgrade, backup/restore, and rollback fault qualification for a named deployment.</li>
      <li>A separate Fabric Warehouse SQL and transactional-workflow comparison; Trino evidence does not transfer to Fabric.</li>
    </ul>

    <p>See the <a href="/docs/research/scorecard">Engine qualification status</a> for the concise evidence summary and the qualification guide for the comparison protocol.</p>

    <h2>Canonical paper</h2>
    <p>The full comparison, decision guide, proof standard, and primary references live in <a href="https://github.com/PruthviProdduturi/Kaveon/blob/dev/docs/research/kaveon-vs-trino.md">Kaveon and Trino: Architectural Comparison</a>.</p>
    <Pager prev={{ href: "/docs/research", title: "Papers & Patents" }} next={{ href: "/docs/research/fabric-sql-endpoint", title: "Engine vs Fabric SQL" }} />
  </div>;
}
