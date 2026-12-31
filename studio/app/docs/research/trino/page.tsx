import { Callout, PageHeader, Pager } from "../../../../components/docs/prose";

export const metadata = { title: "Kaveon vs Trino" };

export default function KaveonVsTrinoDocs() {
  return <div className="docs-prose">
    <PageHeader eyebrow="Research" title="Kaveon vs Trino" lead="An evidence-bounded comparison of Kaveon&rsquo;s Engine with Trino, including the current measured limits and the proof still required." />
    <Callout type="warn"><strong>No performance win is established.</strong> The latest completed AKS comparison matched all 11 results on the 504M-row Delta corpus, but Kaveon was slower on 10 of 11 queries and had lower throughput. The result applies to its pinned images and workload; it is not a general ranking.</Callout>

    <h2>The essential difference</h2>
    <p>Trino is a production-mature distributed SQL federation engine. Kaveon is building one data-intelligence product in which a Rust analytical Engine, deterministic Data Language Model, and BI Studio share a contract. The overlap is distributed analytical SQL; the product boundaries are not the same.</p>

    <table><thead><tr><th>Dimension</th><th>Kaveon</th><th>Trino</th></tr></thead><tbody>
      <tr><td>Core runtime</td><td>Rust and Arrow <code>RecordBatch</code></td><td>JVM coordinator and workers</td></tr>
      <tr><td>Product boundary</td><td>Engine + DLM + Studio</td><td>Distributed SQL engine</td></tr>
      <tr><td>Catalog</td><td>Native single-coordinator durable catalog; adapters are targets</td><td>Connector catalogs and established external integrations</td></tr>
      <tr><td>Distributed execution</td><td>Coordinator/worker stages and exchanges, with selected worker retry and cancellation paths tested locally; scale and failure claims remain workload-specific</td><td>Mature stages, tasks, drivers, splits, exchanges, and scheduling</td></tr>
      <tr><td>Optimization</td><td>Projection and predicate pruning, source statistics, bounded cost-based join choices/reordering, and selected runtime filters; query-shape coverage is limited</td><td>Broad optimizer and connector pushdown capabilities with behavior dependent on statistics, connectors, and configuration</td></tr>
      <tr><td>SQL coverage</td><td>Documented bounded surface; 86 SQL and 51 relational local differential cases have matched Trino 483, but the corpus is finite and not exhaustive</td><td>Substantially broader mature SQL surface and reference documentation</td></tr>
      <tr><td>Client compatibility</td><td>43 declared Trino Python client result/schema/error contract cases passed in the AKS A15 run; full protocol and driver compatibility is not established</td><td>HTTP client protocol, CLI, JDBC, and a broad client ecosystem</td></tr>
      <tr><td>Language intelligence</td><td>Deterministic DLM above Engine</td><td>Outside the engine boundary</td></tr>
    </tbody></table>

    <h2>Latest matched 504M-row result</h2>
    <p>The completed AKS A15 run compared pinned Kaveon image <code>f57ce72…</code> with Trino 483 image <code>db58cc93…</code> on the same version-1 Delta snapshot (504 million rows, 126 active Parquet files, 6.00 GB). Each engine used one coordinator and two workers with matched declared container limits; the suite used concurrency four, five throughput rounds, and 20 latency samples per query per engine. All 11 query outputs matched exactly. Kaveon won median and p95 latency only on <code>count_distinct_user_id</code>; Trino won both on the other ten. Kaveon/Trino latency geometric mean was 2.810×, and exact-result throughput was 0.1660 vs 0.2447 QPS (0.6785×). The performance target failed. All manifest objects were verified, production Kaveon stayed unchanged, and benchmark state was restored. The report does not attest source cleanliness or commit-to-image provenance, and separate worker-retry, spill/recovery, and coordinator-restart gates remain open; this is not clean-source release qualification.</p>

    <h2>Local diagnostics</h2>
    <p>Separate local 504M grouped-scan runs used coordinator execution with no distributed stages and had materially different results: at the default one-reader setting, Kaveon’s median was 33.14 seconds vs 2.60 seconds for Trino 483; an opt-in four-reader run measured 18.55 seconds vs 2.48 seconds. These local candidates are filesystem-cache sensitive, and their source cleanliness was not attested. They are useful for investigating query-path behavior, but do not override the matched AKS comparison or establish cloud performance.</p>

    <h2>What Kaveon must still prove</h2>
    <ul>
      <li>Broader SQL/client semantics across type combinations, nulls, errors, and complete result-delivery behavior.</li>
      <li>Complete the in-progress fanout and batch-size AKS candidates, then improve the 504M paths and repeat on clean immutable builds with controlled cache conditions.</li>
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
