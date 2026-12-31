import { Callout, Code, PageHeader, Pager } from "../../../../components/docs/prose";

export const metadata = { title: "Engine configuration" };

export default function EngineConfigurationDocs() {
  return <div className="docs-prose">
    <PageHeader
      eyebrow="Kaveon Engine"
      title="Configuration"
      lead="Configure the Engine from a TOML file or environment variables. Keep durable state, credentials, and resource limits explicit for each installation."
    />

    <h2>Configuration source and precedence</h2>
    <p>The server reads <code>/etc/kaveon/config.toml</code> by default, or the path supplied as its first argument. Environment variables override matching file settings. Validate the rendered container environment and mounted configuration together; chart defaults are not proof of a live installation&apos;s effective values.</p>
    <Code lang="bash">{`# Start with an explicit configuration file
kaveon-server /etc/kaveon/config.toml`}</Code>
    <p>Before changing a deployment, inspect its rendered Helm values and the live coordinator/worker environment. The chart defaults document a template; they do not reveal installation-specific overrides.</p>

    <h2>Settings by responsibility</h2>
    <div className="engine-table-scroll"><table><thead><tr><th>Area</th><th>Key settings</th><th>Operational guidance</th></tr></thead><tbody>
      <tr><td>Catalog durability</td><td><code>KAVEON_CATALOG_DATABASE_PATH</code></td><td>Place the coordinator&apos;s SQLite catalog on persistent storage. The Engine catalog is coordinator-local metadata; it is not a shared multi-coordinator catalog service.</td></tr>
      <tr><td>Query memory</td><td><code>KAVEON_QUERY_MEMORY_LIMIT_BYTES</code>, <code>KAVEON_DEFAULT_QUERY_MEMORY_LIMIT_BYTES</code>, <code>KAVEON_MEMORY_ADMISSION_LIMIT_BYTES</code></td><td>Set query/task budgets below the process limit with room for runtime and decoder memory. Per-query accounting is not a hard process RSS ceiling. See <a href="/docs/engine/memory">Memory and resource controls</a>.</td></tr>
      <tr><td>Admission</td><td><code>KAVEON_MEMORY_ADMISSION_QUEUE</code>, <code>KAVEON_MEMORY_ADMISSION_WAIT_SECONDS</code></td><td>Bound queued work and how long coordinator statements wait for a complete memory reservation.</td></tr>
      <tr><td>Spill</td><td><code>KAVEON_HASH_SPILL_ROOT</code>, <code>KAVEON_HASH_SPILL_BYTES</code>, <code>KAVEON_HASH_SPILL_PARTITIONS</code></td><td>Configure a writable spill directory and quotas on every role that may spill. Size ephemeral or persistent disk for the intended concurrent workload.</td></tr>
      <tr><td>Exchange compression</td><td><code>KAVEON_EXCHANGE_COMPRESSION</code></td><td>Off by default. Set <code>lz4</code> for LZ4-framed Arrow IPC. Measure the CPU cost and transfer savings together.</td></tr>
      <tr><td>Exchange</td><td><code>KAVEON_COORDINATOR_EXCHANGE_SPOOL</code>, <code>KAVEON_WORKER_EXCHANGE_SPOOL</code>, <code>KAVEON_EXCHANGE_DISK_LIMIT_BYTES</code></td><td>Exchange defaults vary by deployment profile. Keep the effective settings and disk limits consistent with the actual mounted volumes.</td></tr>
      <tr id="result-cache"><td>Result cache</td><td><code>KAVEON_RESULT_CACHE_BYTES</code>, <code>KAVEON_RESULT_CACHE_TTL_SECONDS</code></td><td>The result cache is coordinator-local and stores completed results. Benchmarks should disable it when measuring the underlying execution path.</td></tr>
      <tr><td>Lake access</td><td><code>KAVEON_EXTERNAL_LAKE_ACCOUNT</code>, <code>KAVEON_EXTERNAL_LAKE_CLIENT_ID</code>, <code>KAVEON_EXTERNAL_LAKE_TENANT_ID</code>, cloud workload identity variables</td><td>Grant the Engine identity only the required storage access. Do not place credentials in catalog definitions or publish identity values.</td></tr>
      <tr><td>Transport and security</td><td>Engine TLS, principal/role configuration, exchange and bridge credentials</td><td>Use TLS and separate credentials for client/API and worker traffic. Keep insecure development mode disabled outside local development.</td></tr>
    </tbody></table></div>

    <h2>Complete settings inventory</h2>
    <p>The <a href="https://github.com/PruthviProdduturi/Kaveon/blob/dev/docs/engine/settings.md">complete Engine settings reference</a> documents every supported variable, default, unit, scope, and bound, including per-request settings and CLI variables. Check that reference and the chart values together before changing a production deployment.</p>

    <Callout type="warn"><strong>Do not copy a benchmark profile into production by default.</strong> Benchmark overrides can raise memory, exchange, result, or spill limits beyond what a different node size and disk can safely provide.</Callout>
    <p>See <a href="/docs/engine/storage">Storage and catalogs</a> for lake credentials and snapshots, <a href="/docs/installation">Deploy Kaveon</a> for installation inputs, and <a href="/docs/operations">Operations</a> for health and recovery procedures.</p>
    <Pager prev={{ href: "/docs/engine/memory", title: "Memory and resource controls" }} next={{ href: "/docs/engine/qualification", title: "Qualification" }} />
  </div>;
}
