import { Callout, PageHeader, Pager } from "../../../../components/docs/prose";

export const metadata = { title: "Engine features" };

export default function EngineCapabilitiesDocs() {
  return <div className="docs-prose">
    <PageHeader
      eyebrow="Engine"
      title="Engine features"
      lead="A guide to the Engine’s query language, optimizer, distributed execution, storage, and operational controls. Each feature page explains what it does and where its current boundary lies."
    />

    <Callout type="note">
      <strong>Available describes implemented behavior within a stated boundary.</strong> It does not promise the same latency, scale, or recovery behavior for every workload or deployment. Qualification evidence is tied to a specific build, data snapshot, provider, resource limit, and topology.
    </Callout>

    <h2>Query and execution features</h2>
    <table>
      <thead><tr><th>Feature</th><th>What is available</th><th>Feature guide</th></tr></thead>
      <tbody>
        <tr><td>SQL and Arrow execution</td><td>Supported SQL is bound to typed plans and executed by columnar operators for scans, filters, projections, joins, aggregates, windows, sorting, and set operations.</td><td><a href="/docs/engine/sql">SQL and execution</a> · <a href="/docs/sql-compatibility">SQL compatibility</a></td></tr>
        <tr><td>Query optimizer</td><td>Supported rewrites include predicate and projection pushdown, pruning based on usable metadata, selected statistics-based choices, and runtime filters for qualified plans.</td><td><a href="/docs/engine/optimizer">Query optimization</a></td></tr>
        <tr><td>Statistics and precomputed answers</td><td>Source-versioned statistics guide estimates; exact recorded values and compatible bounded cubes can answer selected queries without scanning the lake.</td><td><a href="/docs/engine/statistics">Statistics and precomputed answers</a></td></tr>
        <tr><td>Distributed execution</td><td>A coordinator constructs stages and assigns executable fragments to workers. Workers process partitions and exchange bounded Arrow data where the plan requires it.</td><td><a href="/docs/engine/distributed">Distributed runtime</a></td></tr>
        <tr><td>Storage and catalogs</td><td>Registered Engine catalogs point to customer data in supported file and table formats. Reads use the table snapshot and provider features listed in the storage matrix.</td><td><a href="/docs/engine/storage">Storage and catalogs</a></td></tr>
        <tr><td>Result caching</td><td>The coordinator can reuse eligible completed results when statement, catalog snapshot, source versions, and session context match.</td><td><a href="/docs/engine/optimizer">Cache eligibility and behavior</a> · <a href="/docs/engine/configuration#result-cache">Cache settings</a></td></tr>
      </tbody>
    </table>

    <h2>Runtime and operations</h2>
    <table>
      <thead><tr><th>Feature</th><th>What is available</th><th>Feature guide</th></tr></thead>
      <tbody>
        <tr><td>Memory and admission</td><td>Process and query budgets, bounded admission queues, resource groups, and configured spill and exchange limits constrain work.</td><td><a href="/docs/memory">Memory and resource controls</a></td></tr>
        <tr><td>Identity and transport</td><td>Engine endpoints can require configured authentication and TLS. Studio requests reach the Engine through FastAPI&apos;s configured bridge.</td><td><a href="/docs/auth">Authentication and access</a> · <a href="/docs/api-reference">API reference</a></td></tr>
        <tr><td>Catalog metadata</td><td>Catalog definitions and related Engine metadata persist in a coordinator-local SQLite/WAL store.</td><td><a href="/docs/engine/storage#engine-catalog">Engine catalog</a> · <a href="/docs/engine/configuration">Configuration</a></td></tr>
        <tr><td>Client and query inspection</td><td>The remote CLI and HTTP query lifecycle support submission, result retrieval, cancellation, and query/worker inspection within the documented API.</td><td><a href="/docs/cli">Kaveon CLI</a> · <a href="/docs/api-reference">API reference</a></td></tr>
      </tbody>
    </table>

    <h2>Boundaries still being qualified</h2>
    <ul>
      <li>SQL behavior across the full combination of types, NULLs, nested values, errors, and clients. Use the compatibility reference for the exact supported cases.</li>
      <li>Optimizer quality and latency across representative cardinalities, distributions, cold and warm caches, and concurrent workloads.</li>
      <li>Worker loss, spill pressure, object-store faults, restart recovery, and sustained mixed-query load beyond the recorded scenarios.</li>
      <li>Coordinator high availability and consistent shared metadata across multiple coordinators.</li>
      <li>Provider-specific identity rotation and recovery, and live qualification of formats/providers marked as implemented but unqualified.</li>
      <li>Direct streaming of exchange data into consumer operators; the current receiver materializes an exchange payload before decoding it.</li>
    </ul>

    <h2>Separate transactional boundary</h2>
    <p>KaveonDB stores transactional Studio product records. The Engine catalog stores SQL catalog metadata. These are separate services and data models: the Engine does not expose general table-changing SQL over lake tables.</p>

    <p>Read <a href="/docs/engine/qualification">Qualification</a> before using an implementation label as a deployment or workload guarantee.</p>
    <Pager prev={{ href: "/docs/engine/architecture", title: "Architecture" }} next={{ href: "/docs/engine/sql", title: "SQL and execution" }} />
  </div>;
}
