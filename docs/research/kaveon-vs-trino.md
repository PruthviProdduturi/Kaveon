# Kaveon Engine and Trino: comparison scope

> Status checked 2026-11-30. This is an evidence-bounded engineering comparison, not a claim that Kaveon is a general Trino replacement or faster overall. Historical local results are not release qualification. The latest completed AKS stock Trino Python DB-API contract run did not pass on the then-deployed Engine image; replacement-image deployment and rerun are pending.

## Executive summary

Trino is a mature distributed SQL engine with a broad connector ecosystem, a detailed SQL and function surface, and established deployment and operational documentation. Kaveon Engine is a Rust and Arrow analytical engine integrated with Kaveon Studio and the deterministic Data Language Model. The Engine implements distributed execution and a bounded SQL surface, but the scope and qualification of those capabilities are narrower than Trino's.

The historical declared local SQL corpus passed against Trino 483, and a separate bounded local client-result fixture passed. Those results prove only their test cases. The latest AKS stock Trino Python DB-API contract run matched 0 of 40 cases on the then-deployed image (27 type-signature parsing failures, 7 HTTP 400 responses, and 6 HTTP 500 responses). A replacement image must be deployed and the contract rerun. On the matched 504-million-row Delta input, the historical local grouped-sum query is exact but materially slower in Kaveon coordinator mode. There is no overall performance win claim.

## Product and engine boundaries

| Area | Kaveon Engine | Trino |
|---|---|---|
| Product boundary | Analytical Engine is one component of Kaveon Studio and DLM; those product layers are outside engine-to-engine performance measurements. | Distributed SQL engine; BI and conversational intelligence are separate products or integrations. |
| Runtime | Rust coordinator and workers; Arrow columnar operators and exchange. | JVM coordinator and workers; connector-provided splits and distributed execution. |
| Client surface | Kaveon HTTP statement API and native CLI. A finite Trino Python client result contract is tested; full protocol or driver compatibility is not established. | HTTP client protocol, CLI, JDBC, and a broad client ecosystem. |
| SQL surface | Broad but explicitly bounded. Exact syntax, types, result behavior, and limits are listed in the [compatibility reference](../reference/engine-sql-compatibility.md). | Much broader SQL language and function documentation; support can vary by connector and type. |
| Optimization | Projection and predicate pruning, source statistics, bounded cost-based join choices/reordering, and selected runtime filters. These are query-shape dependent. | Cost-based planning, connector pushdown, and dynamic filtering with behavior dependent on connectors and configuration. |
| Storage | Native readers for the documented Parquet, Delta, and Iceberg scope. Provider/format support and qualification are tracked separately; implementation is not equivalent to production qualification. | Connector architecture for many data systems, with connector-specific semantics and capabilities. |
| Distributed recovery | Bounded task retry, stage retry, cancellation, and spill paths exist; the tested fault and workload boundaries are explicit in the qualification material. | Mature operational features including optional fault-tolerant execution; behavior depends on configuration and connector support. |
| Metadata authority | Durable single-coordinator Engine catalog. Shared multi-coordinator catalog consistency and failover are not available. | Catalog and connector services are designed for distributed deployments; topology depends on the installation. |

The Kaveon DLM is not an Engine optimization or a substitute for SQL compatibility. It resolves supported natural-language questions against compiled context and may avoid a live scan for eligible answers. DLM context answers must be measured separately from Engine execution when comparing query engines.

## Evidence and qualification status

The local results below are historical development results, not release or production qualification:

- **SQL and client behavior:** 86/86 declared SQL/function differential cases and 38/38 declared Trino Python client result-contract cases matched local Trino 483. The reports identify the tested Kaveon executable but do not attest its clean source provenance. Neither corpus establishes complete SQL or protocol compatibility.
- **504M-row grouped scan:** on the same 126 active Parquet files and pinned Delta snapshot, with both containers limited to 4 CPUs and 8 GiB, `SELECT country, SUM(actions) ... GROUP BY country ORDER BY a DESC LIMIT 50` returned the same 50 rows, schema, and result hash. On one immutable Engine image using the new 32 KiB local read buffer, three warm samples at the default one-reader setting had medians of 33.14 seconds for Kaveon and 2.60 seconds for Trino 483. An opt-in four-reader run measured 18.55 seconds vs 2.48 seconds. Both ran in coordinator mode with no distributed stages. These sequential local runs are filesystem-cache sensitive and came from a dirty source tree; they are not a release or distributed-scale claim.
- **Other workload shapes:** a separate exact-distinct case has shown a Kaveon win, but it does not offset the grouped-scan result or establish a general advantage.

The newer deployed-image client result is a separate gate: the latest completed AKS run of the stock Trino Python DB-API contract matched 0/40 cases on the then-deployed image. It recorded 27 type-signature parsing failures, 7 HTTP 400 responses, and 6 HTTP 500 responses. A replacement Engine image has been published; deployment and rerun are pending. The older 38/38 local client-result fixture is a different contract and must not be used to claim this deployed client boundary passes.

The raw per-run reports, logs, local endpoints, and machine paths remain in maintainer evidence. This paper publishes only the result summary and the limitations needed to interpret it.

## What is implemented and what remains to prove

### SQL and client compatibility

The SQL reference lists supported forms and explicit rejection boundaries. The differential corpus compares decoded rows, names, types, structured signatures, and selected error identities. Remaining work is to expand combinations across types, coercions, NULLs, overflow, error behavior, nested values, and relational shapes; qualify broader client lifecycle behavior; and bind each result to a clean release artifact.

### Query optimization

Kaveon has real optimization mechanisms: column projection, predicate and partition/row-group pruning, statistics-aware estimates, bounded join ordering/distribution, and selected runtime filters. The optimizer does not yet have broad adaptive re-planning or dynamic-filter coverage across all query shapes, formats, and providers. A changed plan is not an improvement until repeated matched runs show lower end-to-end cost with exact results.

### Performance and scalability

The 504M grouped-sum result exposes a large gap on a representative full scan. Instrumentation points to an I/O-wait-heavy coordinator scan with low CPU utilization; it does not yet prove a single root cause. A 32 KiB local read buffer reduced measured file-read calls and improved this query in a rotated local comparison. Four-reader read-ahead further improved the sampled median, but remains opt-in pending randomized comparison on a clean immutable build. Eight readers did not improve over four and are no longer supported. A measured local result must not be described as distributed scaling: the current 504M query used no worker stages.

A performance claim requires a pinned Kaveon artifact and Trino version, identical immutable inputs and query, matched resources, separated cold/warm and result-cache states, alternating repeated runs, exact result/schema checks, end-to-end result delivery timing, throughput under defined concurrency, failure rates, resource use, and a stated cost basis.

### Reliability and operations

Local multi-worker tests cover selected query, worker-loss, cancellation, and cleanup paths. They do not establish coordinator high availability, recovery from arbitrary object-store or disk faults, prolonged mixed-load behavior, multi-coordinator metadata consistency, or a production availability target. Those require explicit fault-injection and sustained-load gates tied to the release and deployment topology.

## Qualification gates before a broad replacement claim

1. Close the declared SQL and client compatibility corpus with exact results, schema, and error behavior; keep unsupported combinations explicit.
2. Repeat the default/four-reader 504M comparison in randomized order on a clean immutable build, improve the grouped-scan path, and separately run it across worker counts while verifying that workers actually execute the work.
3. Measure representative query families, cold and warm latency distributions, concurrency throughput, failures, CPU, memory, bytes read, exchange, spill, and cost.
4. Qualify skewed joins/aggregates, resource exhaustion, cancellation, worker and coordinator faults, storage faults, restart, upgrade, backup/restore, and rollback.
5. Compare Fabric Warehouse SQL separately using its own supported workload and service/resource contract. Do not transfer a Trino result to Fabric.

Until those gates pass, the accurate product statement is that Kaveon Engine is a distributed analytical SQL engine with a documented, bounded feature surface—not that it is broadly faster than or interchangeable with Trino.

## Trino references

- [Overview and concepts](https://trino.io/docs/current/overview.html)
- [Clients and client protocol](https://trino.io/docs/current/client.html)
- [Security](https://trino.io/docs/current/security/overview.html)
- [Administration and fault-tolerant execution](https://trino.io/docs/current/admin/fault-tolerant-execution.html)
- [Query optimizer](https://trino.io/docs/current/optimizer.html)
- [Connectors](https://trino.io/docs/current/connector.html)
- [SQL language and statement support](https://trino.io/docs/current/language.html)
