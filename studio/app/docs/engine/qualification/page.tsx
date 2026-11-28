import { Callout, PageHeader, Pager } from "../../../../components/docs/prose";

export const metadata = { title: "Engine Qualification" };

export default function EngineQualificationDocs() {
  return <div className="docs-prose">
    <PageHeader
      eyebrow="Engine"
      title="Qualification evidence"
      lead="Engine maturity claims are tied to a source revision, immutable image, test scope, and deployment environment."
    />

    <Callout type="note">
      <strong>Latest candidate snapshot: November 28, 2026.</strong> The current Engine image was deployed to Work
      AKS and passed the bounded checks below. The image was built from a dirty working tree based on the recorded
      source revision, so this is deployment evidence for that immutable image—not a clean, published release or
      proof of production-wide reliability.
    </Callout>

    <h2>Work AKS candidate</h2>
    <table><thead><tr><th>Area</th><th>Recorded result</th><th>Scope</th></tr></thead><tbody>
      <tr><td>Source and image</td><td>Base revision <code>a400e675d38778323748b15402b8cdfe451e349b</code>; image <code>sha256:6745722fccd1d6a004488a3811902344feeb95dbd046b3d3c73e2e4ddc80aeb1</code>.</td><td>Image built from the local working tree; the tree was not clean, so the base revision alone does not reproduce every source byte.</td></tr>
      <tr><td>AKS rollout</td><td>Helm release revision 12; coordinator and two workers Ready on the same immutable digest.</td><td>Work development cluster; one coordinator, two workers. No availability or upgrade SLO is claimed.</td></tr>
      <tr><td>SQL semantics</td><td>86 of 86 cases matched exactly, including column types, values, and normalized error identity.</td><td>Pinned inline SQL compatibility fixture; results fetched through the AKS coordinator and both workers. This does not establish full SQL compatibility.</td></tr>
      <tr><td>ADLS access</td><td>Read <code>OpenSource.covid.country_latest</code>: 240 rows; first ordered country was Afghanistan.</td><td>One live read through the Work deployment’s configured external-lake identity. Rotation, writes, and storage-fault recovery remain untested.</td></tr>
      <tr><td>504M-row execution</td><td><code>SUM(actions)</code> returned <code>8446646720</code> in 21.142 seconds. Scan stage completed eight tasks across both workers; final stage completed one task.</td><td>One run against the live 504,000,000-row ADLS table. It is not a matched Trino performance result or a latency guarantee.</td></tr>
      <tr><td>SQL fixture</td><td>SHA-256 <code>ce242405135733a147f50317635dfde85c15cf0e313ee286007a9e710d3eee54</code>.</td><td>Exact inline SQL corpus used for this candidate run.</td></tr>
    </tbody></table>

    <p>The full machine-readable differential report is retained with the local qualification artifacts. Re-run the same fixture against the exact image before promoting these results to a clean release.</p>

    <h2>Previous release snapshot: November 22, 2026</h2>
    <h2>Evidence summary</h2>
    <table><thead><tr><th>Area</th><th>Recorded result</th><th>Scope</th></tr></thead><tbody>
      <tr><td>Rust release checks</td><td>Format, release Clippy, locked release build, and workspace release tests passed; 2,417 test entries were discovered and non-ignored tests passed.</td><td>Recorded source revision; local release build.</td></tr>
      <tr><td>Distributed correctness</td><td>Two-worker Docker smoke passed 12 of 12 exact cases over 500,000 rows with distributed stages observed.</td><td>Recorded Engine image, worker topology, and fixture set.</td></tr>
      <tr><td>Failure and cleanup</td><td>Worker-loss retry returned the exact join result and cleaned exchange data. Pressure and cancellation checks passed. A bounded soak ran 231 queries over 50.25 seconds.</td><td>Local Docker; does not prove cloud node/disk failure or sustained production load.</td></tr>
      <tr><td>Storage</td><td>Release storage suite passed 158 tests; three Azurite-only tests were explicitly ignored.</td><td>Local release suite; live identity, ADLS fault, and S3 qualification are separate.</td></tr>
      <tr><td>Published image</td><td><code>kaveon-engine:a736e3b85e68a49a6a52bd505e2acfde46c35738</code><br /><code>sha256:7d54c7bc2081e36efcceadc3f777e293e89b9bc74173a005a462d096d128c38d</code></td><td>ACR image from the recorded release workflow. A later source tree requires a new build and evidence.</td></tr>
      <tr><td>Web and deployment packaging</td><td>A later CI run passed web lint/type-check/build, API checks, Helm lint/render, and secret scan.</td><td>CI only; the run did not deploy AKS or qualify cloud behavior.</td></tr>
    </tbody></table>

    <h2>What remains unqualified</h2>
    <ul>
      <li>Storage identity rotation, conditional writes, and fault recovery on each target cloud deployment. The candidate snapshot above proves a live ADLS read only.</li>
      <li>Sustained mixed workloads, larger worker counts, high-skew joins and aggregates, and disk-exhaustion recovery.</li>
      <li>Multi-coordinator catalog consistency, backup/restore, and rolling upgrade/rollback.</li>
      <li>Broader SQL semantics, type/function combinations, and published workload-scale performance targets.</li>
    </ul>

    <Callout type="warn">
      The November 28 result is a candidate qualification, not a published release qualification: the image came
      from a dirty working tree and the 504M observation is a single run. A fair performance claim needs repeated,
      matched Kaveon and reference-engine runs on equivalent AKS worker resources, data, cache state, and query
      settings. Promote a capability only with evidence bound to the image and environment being claimed.
    </Callout>

    <h2>Reproduce the local release checks</h2>
    <p>The recorded release checks used these commands:</p>
    <pre><code>{`cargo fmt --all -- --check
cargo clippy --workspace --all-targets --release -- -D warnings
cargo build --workspace --release --locked
cargo test --workspace --release --locked -- --test-threads=1`}</code></pre>
    <p>Distributed Docker, worker-loss, pressure, storage, and soak evidence must be reproduced with the same fixture, container image digest, topology, and runner settings recorded by the release process.</p>

    <Pager prev={{ href: "/docs/engine/storage", title: "Storage and Catalogs" }} next={{ href: "/docs/engine", title: "Kaveon Engine" }} />
  </div>;
}
