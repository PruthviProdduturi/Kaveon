# Engine qualification boundaries

Kaveon Engine capability claims apply to a defined implementation boundary.
They do not automatically imply a latency target, cluster scale, provider
coverage, or recovery guarantee. This page describes how qualification should
be scoped; it is not a report of a particular build or deployment.

## Qualification dimensions

| Area | Define the tested scope | Do not infer |
|---|---|---|
| SQL semantics | Statement forms, types, values, errors, and client-visible result metadata. | Support for every combination of supported syntax and types. |
| Distributed execution | Query shapes, worker count, resource limits, and workload concurrency. | Results for larger clusters, different mixes, or latency targets. |
| Storage and identity | Provider, format, credential path, permissions, and read/write operations. | Other providers, credential rotation, or storage-fault recovery. |
| Operations | Restart, cancellation, worker loss, persistence, upgrade, backup, restore, and rollback scenarios. | Failure modes not exercised or multi-coordinator guarantees. |
| Performance | Equivalent inputs, source snapshot, cache state, concurrency, and compute allocation across repeated runs. | A general performance claim from one favorable run. |

## Comparison protocol

A comparison is valid only for the named Engine build, reference-engine version,
client protocol, workload, and resource topology. Record and hold constant the
following before comparing results:

1. **Input identity.** Use the same immutable source snapshot or byte-identical
   files. Record the manifest or fixture digest, row count, and relevant table
   layout. A shared table name is not proof of shared data.
2. **Query identity.** Pin SQL text, parameters, session settings, result limit,
   and the corpus revision. Include read, join, aggregate, window, and error
   cases that represent the claim; do not extrapolate from one query shape.
3. **Correctness first.** Compare ordered rows where order is specified,
   otherwise compare according to SQL semantics; compare column names, types,
   nullability/signatures where exposed, and stable error category/code for
   expected failures. A performance sample counts only when the correctness
   gate passes.
4. **Comparable resources.** State coordinator and worker count, effective CPU
   and memory limits, storage identity/provider, and spill/exchange settings.
   Compare the same execution scope; coordinator-local execution is not
   distributed scale-out evidence.
5. **Separate cache states.** Measure cold and warm runs separately. Disable
   result caching for query-execution comparisons, or report cache hits as a
   separate product behavior. Alternate engine order and retain individual
   samples rather than reporting only the best run.
6. **Repeat and measure end to end.** Use enough repetitions to report median
   and tail latency for the declared workload. Measure from client submission
   through receipt of the final result page. For throughput tests, define
   concurrency, duration, completed-query denominator, and failure treatment.
7. **Include cost and reliability.** Record CPU time, peak/retained memory,
   bytes read, exchange and spill, failures, retries, and the compute/storage
   cost basis when available. A speed result that changes semantics, fails
   under load, or needs materially more resources is not an unqualified win.

Publish the narrowest accurate conclusion: identify the versions and tested
workload, summarize exact-result/schema outcome and the metric, and state the
limitations. Keep raw per-run JSON, logs, endpoints, account identifiers, and
storage paths in the maintainer evidence store. Public documentation does not
need every raw artifact; it does need enough methodology and scope for readers
to understand what the published result proves.

## Claim levels

| Claim | Minimum evidence |
|---|---|
| SQL form is supported | Parser, binder, and execution coverage for the documented types and semantics, including result metadata and explicit failure behavior. |
| SQL behavior matches a reference | A version-pinned differential case or corpus with exact result/schema/error comparison. State corpus boundaries. |
| A query is faster | Repeated matched runs for the named query, input snapshot, versions, resources, and cache state, with correctness passing first. |
| Workload throughput is higher | A concurrency-controlled run with completed queries, failures, end-to-end latency distribution, and resource/cost measurements. |
| Distributed scale or production readiness | Multi-worker scaling and mixed-load evidence plus fault, security, storage, restart, backup/restore, upgrade, and rollback gates for the claimed deployment. |

No finite corpus proves compatibility for every SQL expression/type combination,
and no single benchmark establishes a general engine ranking.

## Release records

For each release, keep its immutable build identity, procedures, raw results,
and environment details in the internal qualification record. Public product
documentation should state the supported behavior and its limits. Publish a
concise version and qualification scope only when it substantiates a specific
claim; do not publish per-run payloads, credentials, or infrastructure
identifiers.

The product boundaries are documented in the [Kaveon Engine section](https://kaveon.io/docs/engine),
[SQL compatibility reference](../reference/engine-sql-compatibility.md),
[storage guide](storage-and-catalogs.md), and
[distributed runtime guide](distributed-runtime.md). The repository's
qualification procedures are maintained separately from this product
summary.
