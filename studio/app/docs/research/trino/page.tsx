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
      <tr><td>SQL coverage</td><td>Documented bounded surface; 86 declared local differential cases pass against Trino 483, but the corpus is not exhaustive</td><td>Substantially broader mature SQL surface and reference documentation</td></tr>
      <tr><td>Client compatibility</td><td>38 declared Trino Python client result-contract cases pass; full protocol and driver compatibility is not established</td><td>HTTP client protocol, CLI, JDBC, and a broad client ecosystem</td></tr>
      <tr><td>Language intelligence</td><td>Deterministic DLM above Engine</td><td>Outside the engine boundary</td></tr>
    </tbody></table>

    <h2>Current measured boundary</h2>
    <p>On the same pinned 504M-row Delta snapshot, immutable Engine image, and matched 4-CPU/8-GiB containers, Kaveon and Trino returned the same grouped-sum result and schema. With a 32 KiB local read buffer, three warm samples at the default one-reader setting had medians of 33.14 seconds for Kaveon and 2.60 seconds for Trino 483. An opt-in four-reader run measured 18.55 seconds for Kaveon and 2.48 seconds for Trino. Both runs used coordinator execution with no distributed stages. The results are local candidates from a dirty source tree and vary with host filesystem-cache state; they are not release claims or a distributed-scale comparison.</p>

    <h2>What Kaveon must still prove</h2>
    <ul>
      <li>Broader SQL/client semantics across type combinations, nulls, errors, and complete result-delivery behavior.</li>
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
