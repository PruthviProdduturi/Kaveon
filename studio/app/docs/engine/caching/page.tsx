import { Callout, Code, PageHeader, Pager } from "../../../../components/docs/prose";

export const metadata = { title: "Result caching" };

export default function EngineCachingDocs() {
  return <div className="docs-prose">
    <PageHeader
      eyebrow="Engine feature"
      title="Result caching"
      lead="Reuse a complete result when the statement, caller scope, catalog snapshot, source versions, parameters, and session time zone still identify the same query."
    />

    <p>
      The coordinator keeps completed, non-paged query results in a bounded in-memory cache. A hit returns the
      stored columns and rows without scheduling worker work. The cache is an execution optimization; it is not
      the authority for catalog metadata, table data, or Studio product records.
    </p>

    <h2>When a result can be reused</h2>
    <p>The cache key includes every result determinant the coordinator currently tracks:</p>
    <ul>
      <li>Normalized SQL text, catalog, and schema.</li>
      <li>Published catalog snapshot identity and the pinned identity of each resolved source.</li>
      <li>Authenticated authorization scope, so results are not shared across principals or role changes.</li>
      <li>A digest of positional and named parameters, session time zone, and client protocol mode.</li>
    </ul>
    <p>
      SQL normalization folds case and whitespace outside quoted strings and identifiers. Literal contents remain
      significant. Delta versions are included as source pins, alongside the broader source identities used for
      Delta, Iceberg, directory Parquet, and single-file Parquet.
    </p>

    <h2>Freshness and eviction</h2>
    <ul>
      <li>A catalog publish clears the cache and changes the snapshot identity.</li>
      <li>A changed source identity produces a different key, so a previous result cannot answer for the new input.</li>
      <li>Entries expire after the configured time-to-live and are evicted least-recently-used when the byte budget is full.</li>
      <li>A result larger than one eighth of the configured cache budget is not admitted.</li>
      <li>Zero cache bytes disables result caching. Paged responses and <code>EXPLAIN ANALYZE</code> bypass it.</li>
    </ul>

    <h2>Configuration and controls</h2>
    <p>The default coordinator budget is 256 MiB and the default time-to-live is 600 seconds. Set either in the Engine configuration file or with environment variables:</p>
    <Code lang="toml">{`[result_cache]
bytes = 268435456
ttl_seconds = 600`}</Code>
    <Code lang="bash">{`KAVEON_RESULT_CACHE_BYTES=268435456
KAVEON_RESULT_CACHE_TTL_SECONDS=600`}</Code>
    <p>A query can bypass the cache with <code>SET SESSION result_cache = false</code> or the equivalent request setting. Administrators can clear the cache through the Engine cache endpoint. Cache statistics expose enabled state, budget, current entries and bytes, hits, misses, evictions, expirations, and refused insertions.</p>

    <Callout type="warn">
      The result cache is coordinator-local and in-memory. It does not survive a coordinator restart and is not a
      distributed cache shared by workers or coordinators. Disable it when measuring execution performance, or
      report cache-hit timings separately from scans and computation.
    </Callout>

    <p>See <a href="/docs/engine/optimizer">Query optimization</a> for plan changes and <a href="/docs/engine/configuration#result-cache">Configuration</a> for the complete settings reference.</p>
    <Pager prev={{ href: "/docs/engine/distributed", title: "Distributed runtime" }} next={{ href: "/docs/engine/storage", title: "Storage and catalogs" }} />
  </div>;
}
