# Operations and roadmap

This page separates shipped runtime mechanisms from the evidence still needed for broader cloud and production claims. A feature can be available while its scale, failure, or deployment envelope remains unqualified.

## Operational surfaces

The coordinator exposes health/readiness, statement execution, bounded query history, query state and cancellation, cluster/node status, catalog metadata, cache and transaction details, task/exchange information, metrics, and the Engine UI. See the [HTTP API reference](../reference/api.md) and [settings reference](settings.md).

Query history uses a bounded local coordinator journal and can be restored across a coordinator restart. Historical task telemetry, execution plans, and result rows are not recreated from a history record. Result caching is coordinator-local and follows the configured cache policy.

Internal worker traffic uses a separate exchange credential. The Engine has authenticated principals, role checks, TLS, memory admission, resource groups, cancellation, retries, and bounded spill paths. These mechanisms do not by themselves prove credential rotation, tenant isolation, cloud disk-failure recovery, or high-availability catalog consistency.

## Implemented capabilities with broader qualification still open

| Area | Current position | Remaining evidence |
|---|---|---|
| Parquet directory tables | Local directory listing, partition-column handling, and pruning are implemented and have focused regression coverage. | Live cloud listing, authorization, visibility, and throughput for each target provider. |
| Semi/anti joins | Supported keyed and residual forms include the documented Q21 shape; correctness coverage reaches TPC-H Q21. | SF100 resource pressure, spill, and sustained execution behavior. |
| Aggregate/join spill | Spill paths and focused correctness/cleanup tests exist. | Skew, disk exhaustion, interruption, and prolonged multi-worker workloads on the target deployment. |
| Distributed execution | Multi-worker Docker execution and injected worker-loss/cancellation cases are covered on recorded images. | Current-release image evidence, cloud node/disk faults, rolling upgrades, and long mixed-workload runs. |
| Engine catalog | Durable SQLite/WAL metadata for a single coordinator. | Cross-coordinator ordering, invalidation, conflicts, and recovery are not implemented as an HA metadata service. |
| Authentication and transport | Principal/role checks and TLS are implemented and used by deployments. | Rotation/revocation, tenant-isolation, policy, and end-to-end recovery tests on the target identity setup. |

## Development areas

- Broaden dynamic-filter integration and planner coverage; the current runtime-filter path is limited to selected join and scan shapes. Expand cost-based/adaptive planning beyond those bounded choices.
- Qualify end-to-end backpressure with slow consumers and sustained multi-worker traffic.
- Broader SQL/type/function combinations and larger reproducible scale workloads.
- Extend table maintenance through the format-owned commit protocols; current `OPTIMIZE` rewrites Parquet only and refuses Delta and Iceberg.
- Multi-coordinator catalog consistency and high-availability recovery.
- Live qualification of additional storage-provider and format combinations.

## Release evidence

Qualification records are tied to a specific source revision or immutable image, workload, storage identity, and worker topology. The public [qualification summary](qualification-evidence.md) describes the current scope; maintainer records hold exact image identifiers and run reports. Do not extend a result to a different build or deployment without rerunning the relevant gates.

Production qualification requires a named image, workload, worker topology, storage identity, and reports for correctness, concurrency, faults, security, backup/restore, upgrade, and rollback. The [Engine overview](/docs/engine) summarizes the maturity boundary; the [readiness rubric](../engineering/engine-readiness-qualification.md) defines the release gates.
