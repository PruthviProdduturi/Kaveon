# Engine

Kaveon Engine is Kaveon’s distributed columnar SQL engine. It plans supported analytical queries centrally, executes vectorized work across workers, and reads registered lake data in place. KaveonDB owns Studio’s transactional product records; Kaveon Engine has a separate catalog for analytical metadata.

## Vision

The Engine keeps three responsibilities explicit:

- **Plan once.** The coordinator resolves the caller-visible catalog and source snapshots, binds SQL, applies supported optimizer rules, and builds the stage graph.
- **Execute in parallel.** Workers run validated fragments over Arrow batches and exchange bounded intermediate partitions.
- **Keep data in place.** Readers access registered local or object-storage paths. Provider, format, identity, and protocol boundaries are stated in the storage guide.

This is an analytical query engine, not a general table-mutation interface or a shared multi-coordinator database. Transactional writes for Studio product records use KaveonDB.

## Architecture

![Kaveon Engine architecture: clients submit SQL to a coordinator; workers execute distributed fragments over pinned lake snapshots; Engine catalog metadata and KaveonDB product state have separate owners](../../studio/public/docs/architecture/kaveon-engine-architecture.svg)

The coordinator owns session and catalog resolution, planning, admission, stage scheduling, cancellation, retry decisions, and root-result collection. Workers execute the assigned fragments and report task state. When a plan requires repartitioning, workers exchange bounded Arrow IPC data. Workers read the pinned table inputs directly; table data does not pass through the coordinator.

The native Engine catalog currently uses coordinator-local SQLite/WAL. It is not a shared high-availability metadata service. KaveonDB is a separate transaction authority for datasets, charts, dashboards, query history, and other Studio product records; it is outside the Engine's analytical query data path.

### Query lifecycle

`Connect → resolve and bind → optimize and plan → admit and schedule → execute and exchange → collect and return`

The [architecture guide](/docs/engine/architecture) shows this flow in one diagram and names the owner of each phase. Keeping a single canonical diagram avoids two similar images drifting apart.

## Capabilities

The [Engine overview](/docs/engine) presents the product and links to focused subsystem guides. The [capability map](/docs/engine/capabilities) separates implemented behavior, planned work, and qualification evidence still required. Each guide defines its behavior and supported boundaries.

| Capability | Guide |
|---|---|
| SQL language and execution | [SQL and execution](/docs/engine/sql) |
| Syntax, functions, types, and result semantics | [SQL compatibility](/docs/engine/sql-compatibility) |
| Implementation status and planned capabilities | [Capabilities](/docs/engine/capabilities) |
| Query optimization and plan inspection | [Query optimization](/docs/engine/optimizer) |
| Distributed stages, exchange, retry, and cancellation | [Distributed execution](/docs/engine/distributed) |
| Result caching | [Result caching](/docs/engine/caching) |
| Lake formats, snapshots, and Engine catalogs | [Storage and catalogs](/docs/engine/storage) |
| Parquet compaction and clustered rewrites | [Storage and catalogs](/docs/engine/storage#parquet-maintenance) |
| Admission, memory accounting, and spill | [Memory and resource controls](/docs/engine/memory) |
| Configuration and qualification | [Configuration](/docs/engine/configuration) · [Qualification](/docs/engine/qualification) |

Each guide states the query shapes and deployment conditions covered by its evidence. Implemented behavior does not, by itself, establish a production-scale performance or reliability guarantee.

## Availability and evidence

Feature availability is bounded by the listed SQL forms, type combinations, storage paths, and execution shapes. Performance or reliability claims apply only to the exact build and workload that were measured. Local Docker evidence is not cloud or production qualification.

Qualification should identify the build, SQL and parameters, immutable input snapshot, client-visible schema and exact results, worker topology, resource limits, cache state, repeated latency samples, failures, and resource use. See the [qualification summary](qualification-evidence.md) for the current evidence scope and limitations.

## Related product guides

- [Deploy Kaveon](/docs/installation) — installation and infrastructure.
- [Kaveon CLI](/docs/cli) — install, connect, query, and administer Engine catalogs.
- [Authentication and access](/docs/auth) — identities and access behavior.
- [Operations](/docs/operations) — health, maintenance, and deployment operations.
- [Settings reference](settings.md) — supported Engine settings, defaults, units, and limits.
- [HTTP API](../reference/api.md) — platform and Engine endpoints.
