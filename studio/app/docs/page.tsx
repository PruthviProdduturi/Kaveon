import { PageHeader, Callout, Pager } from "../../components/docs/prose";

export const metadata = { title: "Introduction" };

export default function DocsIntro() {
  return (
    <div className="docs-prose">
      <PageHeader
        eyebrow="Introduction"
        title="Kaveon documentation"
        lead="Kaveon is a unified data intelligence platform built from three connected pillars: the Data Language Model, Kaveon Engine, and Kaveon Studio. KaveonDB provides transactional product state; the Engine analyzes governed lake data in place."
      />

      <h2>The idea</h2>
      <p>
        Most analytics stacks are assembled. You run a BI tool, point it at someone else&rsquo;s query engine,
        bolt an LLM onto the front for natural language, and move data between all three. Every seam is a
        place where cost, latency, and correctness leak.
      </p>
      <p>
        Kaveon Intelligence is built as <strong>one system with three connected pillars</strong>. The Engine provides
        distributed analytical execution, the language layer resolves supported questions deterministically, and the Studio
        brings those capabilities into one product experience. A question resolves through
        inspectable rules rather than a model&rsquo;s guess. The studio is the surface over both, not the
        product boundary.
      </p>

      <h2>Three pillars of Kaveon</h2>
      <table>
        <thead>
          <tr><th>Pillar</th><th>What it is</th><th>Maturity</th></tr>
        </thead>
        <tbody>
          <tr>
            <td><strong><a href="/docs/engine">Kaveon Engine</a></strong></td>
            <td>A distributed, vectorized SQL engine in Rust over Arrow, with its own parser, planner, optimizer, storage readers, and worker runtime.</td>
            <td>Available · AKS qualification in progress</td>
          </tr>
          <tr>
            <td><strong><a href="/docs/dlm">Kaveon DLM</a></strong></td>
            <td>The Data Language Model: compiles per-dataset context, then answers questions by resolving them against that context. No hosted LLM on this path.</td>
            <td>Shipping</td>
          </tr>
          <tr>
            <td><strong><a href="/docs/studio">Kaveon Studio</a></strong></td>
            <td>SQL Lab, semantic datasets, 37 chart types, dashboards with cross-filtering, and administration.</td>
            <td>Shipping</td>
          </tr>
        </tbody>
      </table>

      <h2>What makes it different</h2>
      <p>
        <strong>Deterministic language, not a model call.</strong> Ask &ldquo;active users by plan last
        quarter&rdquo; and the DLM routes it to a dataset, resolves the entities, and either answers from
        precomputed context or assembles SQL. Given the same dataset context, supported questions resolve
        reproducibly, without a hosted-model call or model latency on that path. Generative approaches cover broader phrasing; this one is
        reproducible and auditable. See <a href="/docs/nl-to-sql">DLM · NL→SQL</a>.
      </p>
      <p>
        <strong>Answers without a scan.</strong> The DLM precomputes metric totals, per-dimension
        breakdowns, and low-cardinality dimension pairs when it compiles a dataset. Common questions are
        served from that context with no database round trip; only uncovered shapes fall through to a live
        query. The UI always tells you which path answered you. See <a href="/docs/freshness">Freshness</a>.
      </p>
      <p>
        <strong>Your data stays where it is.</strong> The direction is the Live Lake Path — Engine reads
        Parquet and Delta in your storage without a mandatory import step. Today that means the local filesystem
        and ADLS Gen2; S3 object-store support is implemented, while live-provider qualification and broader Iceberg coverage remain staged. See{" "}
        <a href="/docs/engine/storage">Storage &amp; Catalogs</a>.
      </p>

      <Callout type="note">
        Kaveon is open source under MIT and self-hosted. The supported DLM question path resolves against
        compiled dataset context and does not require a hosted model.
      </Callout>

      <h2>Where the project actually is</h2>
      <p>
        These docs separate what runs today from what is designed but unbuilt, and they say which is which
        on every page. The two things worth knowing before you read further:
      </p>
      <ul>
        <li>
          <strong>Studio, the API, and the DLM are the shipping product.</strong> They run in production and
          query your registered SQL sources directly.
        </li>
        <li>
          <strong>Engine implements a distributed analytical SQL path and is deployed to the Work AKS
          environment for qualification.</strong> The latest completed Trino Python client-contract run on
          the deployed image did not pass; client compatibility, broader SQL combinations, scale, and
          failure recovery remain release gates. No broad cloud-production or performance claim is established.
        </li>
      </ul>

      <Callout type="tip">
        Want it running locally? The <a href="/docs/quickstart">Quickstart</a> brings up the whole stack —
        Studio, the API, and a two-worker Engine cluster — with one command, and no database to install.
      </Callout>

      <h2>Choose your path</h2>
      <table>
        <thead><tr><th>If you want to…</th><th>Start here</th></tr></thead>
        <tbody>
          <tr><td>Run Kaveon locally and try it</td><td><a href="/docs/quickstart">Quickstart</a></td></tr>
          <tr><td>Deploy and operate it</td><td><a href="/docs/installation">Deploy Kaveon</a> · <a href="/docs/operations">Operations</a></td></tr>
          <tr><td>Understand the model before committing</td><td><a href="/docs/concepts">Core concepts</a></td></tr>
          <tr><td>See how the pieces fit</td><td><a href="/docs/architecture">Architecture</a></td></tr>
          <tr><td>Evaluate or develop the query engine</td><td><a href="/docs/engine">Kaveon Engine</a></td></tr>
          <tr><td>Understand deterministic NL→SQL</td><td><a href="/docs/dlm">Data Language Model</a></td></tr>
          <tr><td>Integrate programmatically</td><td><a href="/docs/api-reference">API reference</a></td></tr>
          <tr><td>Read the underlying research</td><td><a href="/docs/research">Papers &amp; patents</a></td></tr>
        </tbody>
      </table>

      <h2>How these docs are organized</h2>
      <ul>
        <li><strong>Getting Started</strong> — what Kaveon is, a local quickstart, and core concepts.</li>
        <li><strong>Deploy &amp; Operate</strong> — installation, deployment topology, auth and RBAC, operations, troubleshooting, upgrades, and releases.</li>
        <li><strong>Platform</strong> — architecture, the API surface, and the connector matrix.</li>
        <li><strong>Studio</strong> — SQL Lab, charts, dashboards, semantic datasets, and data sources.</li>
        <li><strong>Intelligence</strong> — Kaveon Intelligence, the Data Language Model, NL→SQL, and freshness-based routing.</li>
        <li><strong>Engine</strong> — architecture, SQL, query optimization, distributed execution, storage, memory, and qualification boundaries.</li>
        <li><strong>CLI</strong> — installation, authenticated connections, interactive commands, catalog administration, and automation.</li>
        <li><strong>Research</strong> — technical papers, the patent disclosure, and comparisons with other engines.</li>
      </ul>
      <p>
        Pages show a status badge and, when recorded, a verification date. Desktop pages have an outline on the
        right; the sidebar filter searches titles, descriptions, keywords, and body text.
      </p>

      <Pager next={{ href: "/docs/quickstart", title: "Quickstart" }} />
    </div>
  );
}
