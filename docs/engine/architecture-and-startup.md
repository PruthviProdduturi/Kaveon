# Engine architecture

Kaveon Engine is the distributed SQL runtime in Kaveon. It is a Rust service
with a coordinator/worker execution model and Arrow-based columnar operators.
The coordinator owns query control and planning; workers execute assigned
fragments against a pinned source snapshot.

![Kaveon Engine architecture: clients, coordinator, workers, customer lake storage, and separate KaveonDB product records](../reference/kaveon-engine-architecture.svg)

The [query lifecycle diagram](../reference/kaveon-engine-pipeline.svg) shows
how a statement moves from binding and optimization through worker execution
and result delivery.

## System boundaries

| Component | Responsibility | Boundary |
|---|---|---|
| SQL clients | The Kaveon CLI and supported HTTP clients submit SQL directly to the coordinator. Studio reaches it through FastAPI's Engine bridge. | The bridge forwards authenticated principal and role context when configured. Direct clients use the Engine endpoint's configured security and transport. |
| Coordinator | Resolves the catalog snapshot, parses and binds SQL, optimizes the plan, builds stages, applies admission, schedules tasks, tracks retries and cancellation, and returns root results. | One coordinator owns its catalog metadata. There is no active-active shared catalog or coordinator failover. |
| Workers | Validate versioned fragments; scan assigned splits; run physical operators; publish exchange outputs; report task results and metrics. | Workers execute work but do not own client sessions or Kaveon Studio product records. |
| Lake storage | Holds customer-owned Parquet files and supported table-format snapshots. Workers read the registered source in place. | Format, provider, credential, and recovery scope is specific to the matrix in [Storage and catalogs](storage-and-catalogs.md). |
| Engine catalog | Stores Engine catalog definitions and related metadata in coordinator-local SQLite/WAL. Startup reconstructs an in-memory planning view from it. | It is not a shared metastore and is not the KaveonDB product-record store. |
| KaveonDB | Stores transactional Studio product records such as datasets, charts, and dashboards. | It is a separate service and authority; it is not the SQL catalog used to resolve lake tables. |

## Query lifecycle

1. **Receive.** A client submits SQL and session context. The Engine associates
   the request with its authenticated principal and client metadata.
2. **Resolve and bind.** The coordinator resolves catalog objects against a
   query snapshot, then validates names, types, and supported SQL forms.
   Unsupported or invalid statements fail before worker dispatch.
3. **Optimize.** Supported rewrites use the available statistics and source
   metadata. Predicate and projection pushdown, pruning, join choices, and
   runtime filters apply only to qualified plan shapes. Conservative behavior
   preserves rows when metadata is absent or uncertain.
4. **Build stages.** The physical plan becomes a stage graph. The coordinator
   serializes versioned executable fragments and assigns scan partitions and
   exchange destinations.
5. **Admit and schedule.** Query and resource-group limits govern admission.
   The coordinator assigns tasks to available workers and tracks retries,
   cancellation, and completion.
6. **Read and execute.** Workers read assigned files and process Arrow batches
   with the supported scan, filter, projection, join, aggregate, sort, window,
   and set operators.
7. **Exchange as needed.** Distributed plans repartition or broadcast bounded
   Arrow IPC data. The receiving worker can decode batches as the download
   continues. A replayable spool retains the bytes for repeat reads.
8. **Return and record.** The coordinator collects the root result, applies the
   requested delivery mode, and records query state and execution telemetry.

Results are materialized by default; clients may request paged delivery. A
cache hit can avoid executing the query plan, so qualification runs control
cache state explicitly.

## Studio and direct-client paths

The Studio path is `Studio → FastAPI → Engine bridge → coordinator`. FastAPI
uses `KAVEON_ENGINE_URL` and the configured bridge credential and, when
configured, forwards the signed-in principal and role. SQL Lab, supported DLM
live queries, catalog operations, and the Engine console use this bridge.
Context answers from the DLM are a separate path and do not execute a live
Engine query.

The direct-client path is `Kaveon CLI or supported HTTP client → coordinator`.
The remote CLI submits queries to the Engine. Its explicit embedded local mode
is a separate execution mode and does not use the distributed coordinator.

## Startup and readiness

The server loads TOML configuration and environment overrides, detects the
process/container memory limit, initializes admission and query memory
controls, opens and migrates the native catalog, reconstructs the planning
snapshot, initializes query history/cache/lifecycle/exchange state, and binds
the configured HTTP or HTTPS endpoint. Workers register and heartbeat with the
coordinator.

Coordinator readiness confirms that its required local state is usable.
Worker health confirms process availability; neither check establishes
qualification for every query, provider, or cluster size. Compose and Helm
defaults describe possible installations, not evidence for a particular
deployment. See [Deploy Kaveon](https://kaveon.io/docs/installation) and
[Operations](../operations-troubleshooting.md) for deployment and service
procedures.

## Runtime crates

| Crate | Responsibility |
|---|---|
| `core` | Shared SQL/runtime types, plans, executable fragments, catalog contracts, memory accounting, and telemetry. |
| `sql` | SQL parsing and logical-plan construction for the supported language boundary. |
| `optim` | Name/type binding, logical rewrites, statistics-aware decisions, and physical-planning support. |
| `storage` | Local and object-store readers, snapshot resolution, split planning, pruning, and scan metrics. |
| `exec` | Arrow-based physical operators, local parallelism, spill-aware operators, and aggregate state. |
| `catalog` | Coordinator-local SQLite/WAL catalog metadata and catalog lifecycle. |
| `server` | Coordinator and worker APIs, scheduling, exchange, result delivery, security, and operations. |
| `cli` | Remote Engine client, interactive shell, and explicitly selected embedded local mode. |

## Reliability limits

- Catalog metadata is local to one coordinator. Multi-coordinator consistency
  and coordinator high availability are not provided by this design.
- Selected worker/task failures are retryable. Do not read this as a guarantee
  that every plan, failure point, or partially delivered result can recover.
- Exchange and spill have configured bounds. Overlapping download and decoding
  still requires temporary disk space. Stage dependencies can still require
  the producer stage to finish before consumers start.
- Authentication and TLS mechanisms are implemented. Credential rotation,
  tenant isolation, broad cloud recovery, and sustained production availability
  require separate qualification.
- Provider/format behavior and performance depend on the exact image, source
  snapshot, credentials, worker topology, and workload.

Use the [Engine feature map](https://kaveon.io/docs/engine/capabilities) for
current feature boundaries and the [qualification summary](qualification-evidence.md)
for the evidence required to make a release or performance claim.
