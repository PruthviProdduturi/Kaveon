# Kaveon Architecture

> **Talk to your data.** A unified data intelligence platform built around Kaveon Studio, the deterministic Data Language Model, and Kaveon Engine.

This is the architectural contract for the repository. It separates verified runtime behavior from target design so roadmap intent is never mistaken for a shipped capability.

| Marker | Meaning |
|---|---|
| **Implemented** | Present in the current `dev` runtime |
| **Alpha** | Implemented but incomplete, unintegrated, or not production-ready |
| **Target** | Approved direction, not a current runtime capability |
| **Legacy** | A migration path intended for retirement |

Current capability is defined by the implementation and its tests. Release
and qualification snapshots are captured in [STATUS.md](STATUS.md) and the
relevant qualification reports; neither file is an activity log. Interface
ownership and design decisions belong in the pull request or issue that
introduced them.

For the connected system view, including analytical query stages, transactional
record flow, storage boundaries, and recovery evidence, see
[Kaveon connected architecture](docs/reference/kaveon-connected-architecture.md).

The single approved poster is the PostgreSQL-free
[Kaveon future architecture](docs/reference/kaveon-unified-architecture-future.svg).
It is a target-state visual; the connected architecture document remains the
technical reference for current versus target capability boundaries.

## Platform at a glance

<div align="center">
  <img src="docs/reference/kaveon-platform-architecture.svg" alt="Studio and DLM route analytical work to Kaveon Engine, which reads customer-owned lake storage directly" width="1100" />
</div>

| Pillar | Responsibility |
|---|---|
| **Kaveon Studio** | Dashboards, chart construction, SQL Lab, datasets, and administration |
| **Kaveon DLM** | Deterministic dataset routing, intent resolution, compiled answers, and SQL generation without a hosted LLM |
| **Kaveon Engine** | Rust catalog resolution, SQL optimization, vectorized operators, and distributed stage execution over local Parquet, Delta, and Iceberg; local release qualification is recorded, while cloud operational gates remain explicit |

The defining data model is the **Live Lake Path**: Kaveon reads data in the customer’s storage without mandatory import. **Optimized ingest** is an explicit target mode that writes sorted, partitioned, compressed data back into customer-controlled storage. The current internal enum still calls this access pattern `Shortcut`; that implementation name is not the product concept.

### Non-goals

- Kaveon is not an LLM wrapper.
- Kaveon Engine does not embed DuckDB, Trino, Spark, or another query engine.
- The Live Lake Path does not require Kaveon to own or duplicate customer data.
- Dashboards are one surface over the platform, not the product boundary.

## What runs today

The analytical and product-transaction paths are integrated through Studio and
FastAPI. KaveonDB is the native authority for product metadata, catalog state,
and transactional records. PostgreSQL is not a runtime dependency; the
remaining PostgreSQL adapters are explicitly legacy migration/reconciliation
paths and fail closed when native mode is selected.

### Shipping application path — implemented

```mermaid
flowchart LR
    Browser[Browser] -->|session cookie| Studio[Next.js Studio]
    Studio -->|same-origin proxy\ntrusted identity headers| API[FastAPI API]
    API --> DLM[DLM context and routing]
    API --> Engine[Kaveon Engine bridge]
    API --> Tx[KaveonDB typed product records]
    API -->|optional legacy migration / replay| Legacy[(External SQL source)]
    API -->|registered-source passthrough| SQL[(External SQL sources)]
```

The browser calls the Next.js proxy rather than constructing trusted API
identity headers. FastAPI owns product services and routing. Retirement-mode DLM
generation scans through the Engine, publishes a create-only compiled artifact
to ADLS, and commits its definition/run records in KaveonDB; serving verifies the
artifact revision and hash and has no PostgreSQL fallback. Registered external
SQL sources remain an explicit passthrough path rather than Engine federation.

### Rust Engine path — distributed, locally release-qualified

```mermaid
flowchart LR
    Client[Remote CLI or HTTP client] --> Coordinator[Engine coordinator]
    Coordinator --> EngineCatalog[(Engine catalog<br/>coordinator-local SQLite / WAL)]
    Coordinator --> Parser[SQL + optimizer]
    Parser --> Graph[Stage graph + executable fragments]
    Graph --> Workers[Engine workers]
    Workers <-->|Authenticated Arrow IPC exchange| Workers
    Workers --> Reader[Registered lake readers]
    Reader --> Lake[(Customer-controlled lake<br/>local or configured object storage)]
    Workers -->|Root Arrow results| Coordinator
    API[Platform API] --> ProductState[(KaveonDB product records)]
```

Today the Engine queries local Parquet, Delta, and Iceberg tables, plus Parquet and Delta objects in ADLS Gen2 through ranged object-store reads. The Iceberg reader and shared S3 object-store reader are implemented, but Iceberg has only local qualification and S3 has no live-bucket qualification yet. The coordinator builds validated stage DAGs and versioned fragments for scan/filter/project, partial/final aggregates, Sort/TopN/limit, and repartitioned or broadcast joins. Workers execute deterministic partitions, exchange Arrow IPC payloads, and support bounded retry/cancellation lifecycle behavior. Delta snapshot resolution requires supported JSON commits or v1 checkpoints; broader Delta protocol-v2 features remain unsupported. Studio and FastAPI route native analytical work and DLM scans through the Engine bridge; registered external SQL sources use a separate passthrough path rather than Engine federation. Python bindings remain a scaffold.

HTTP query records are inserted at submission and retain measured analysis, physical-planning, execution, and result-serialization durations. Completed storage scans report files opened, row groups considered/read/pruned, selected compressed Parquet bytes, emitted rows and batches, Delta snapshot time, footer time, read time, and throughput. Completed distributed stages report their worker tasks, partitions, elapsed time, output rows, Arrow batches, and transport bytes. The shared telemetry types distinguish a measured zero from an unavailable value. Physical operator CPU/memory, blocked time, spill, and live task updates are not yet emitted.

## Engine architecture

<div align="center">
  <img src="docs/reference/kaveon-engine-pipeline.svg" alt="SQL flows through logical planning and vectorized execution into direct Parquet reads" width="1100" />
</div>

### Crate boundaries

```text
kaveon-cli ─────> kaveon-server ──> kaveon-sql ──> kaveon-optim
                       │                                │
                       ├──> kaveon-catalog              v
                       ├──> stage / fragment planner -> kaveon-exec
                       └──> scheduler / exchange         │
                                                          v
                                                   kaveon-storage
                                                          │
                                                          v
                                                Arrow / Parquet / Delta

kaveon-core: shared errors, expressions, catalog, fragment, exchange, memory, and telemetry contracts
kaveon-catalog: native Engine catalog metadata plus KaveonDB product-transaction primitives; the authorities are distinct
kaveon-optim: wired logical filter pushdown and predicate conversion
kaveon-python: Python boundary (scaffold)
```

Storage does not import SQL or execution abstractions. Shared boundaries live in `kaveon-core`:

```rust
pub trait BatchSource {
    fn schema(&self) -> &SchemaRef;
    fn next_batch(&mut self) -> Result<Option<RecordBatch>>;
}

pub trait BatchOperator {
    fn schema(&self) -> &SchemaRef;
    fn next_batch(&mut self) -> Result<Option<RecordBatch>>;
}
```

`RecordBatch` is the unit of execution. Storage produces batches; execution operators pull and transform them.

### Capability truth

The status below describes capability scope, not an unrestricted production or
cloud-parity claim. The current local release qualification covers the locked
build, distributed Docker topology, storage readers, transactions, security,
cache, pressure, soak, CLI, differential SQL, and optimized test suites. AKS,
ADLS failure recovery, backup/restore, rollback, and multi-coordinator gates
remain separate; see the [readiness qualification](docs/engineering/engine-readiness-qualification.md).

| Capability | State | Notes |
|---|---|---|
| Local Parquet scan | **Implemented** | Streaming batches, metadata, strict projection |
| Local Delta scan | **Implemented** | Checkpoint/tail replay, tombstones, multipart completeness, version-gap rejection, and snapshot-pinned streaming are locally qualified |
| Row-group pruning | **Implemented** | Conservative statistics pruning; planner supplies pushed filters and retains residual evaluation |
| Filter and projection | **Implemented** | Batch operators |
| Hash aggregate | **Implemented** | Local and distributed partial/final COUNT/SUM/MIN/MAX/weighted AVG/exact DISTINCT with bounded memory and spill qualification |
| Limit | **Implemented** | Physical operator |
| Sort / TopN | **Implemented** | Vectorized local/distributed execution with bounded external merge and exact ordering/null semantics |
| Filter pushdown | **Implemented** | Wired optimizer pass converts safe predicates while retaining the row filter |
| Distributed execution | **Implemented** | Validated fragments cover scans, aggregates, Sort/TopN, joins, retry, cancellation, bounded admission, and worker-loss recovery in the qualified local topology |
| Exchange foundation | **Implemented** | Authenticated Arrow IPC, deterministic partitioning, byte bounds, idempotency, bounded buffering, retries, fencing, and cleanup are locally qualified |
| Native Engine catalog | **Implemented** | Coordinator-local SQLite/WAL definitions, revisions, lifecycle, audit, statistics, and restart reconstruction; distinct from KaveonDB product transactions |

### Catalog identity

```text
Catalog
└── Schema
    └── Table
        ├── location
        ├── format: Parquet | Delta | Iceberg
        └── access: Shortcut | Optimized
```

The Engine catalog separates logical `catalog.schema.table` identity from physical location. SQLite/WAL stores native Engine catalog definitions and revisions; `CatalogManager` is the coordinator's process-local planning snapshot. KaveonDB separately stores typed Studio product records through its object-backed transaction protocol. The platform's catalog-source synchronization API publishes a registered storage definition into the Engine catalog; it does not register schemas or tables. Executable fragments carry the resolved source URI and data format, so workers do not depend on divergent local catalog state. External Hive Metastore, Glue, Unity Catalog, and Iceberg REST adapters are contracts—not implemented connectivity. See [Engine catalog architecture](engine/CATALOG.md).

### Target lake-read path

```mermaid
flowchart LR
    Resolve[Resolve table] --> Snapshot[Resolve table snapshot]
    Snapshot --> Files[Partition and file pruning]
    Files --> Groups[Column and row-group pruning]
    Groups --> Ranges[Bounded parallel range reads]
    Ranges --> Batches[Arrow RecordBatch stream]
    Batches --> Execute[Vectorized operators]
```

Correctness dominates pruning aggression. Missing, nested, inexact, incompatible, or incomparable statistics must retain data. Unsupported table-protocol features must fail closed rather than return incomplete results.

## Query lifecycles

### DLM context hit — implemented

<div align="center">
  <img src="docs/reference/kaveon-dlm-flow.svg" alt="DLM compiles dataset context and serves matching questions without a warehouse scan" width="900" />
</div>

1. Studio sends a question or chart intent through its authenticated proxy.
2. FastAPI resolves and normalizes the dataset request.
3. DLM checks compiled-context coverage and freshness.
4. A covered request returns a deterministic answer without scanning the source.
5. An uncovered request falls through to one live semantic query.

### Engine statement — locally release-qualified scope

1. `POST /v1/statement` accepts SQL.
2. `kaveon-sql` creates a logical plan.
3. The optimizer applies safe filter/projection pruning and the coordinator creates a stage graph plus versioned executable fragments.
4. Workers scan deterministic Parquet row-group or Delta-file partitions and execute vectorized operators.
5. Intermediate stages move authenticated Arrow IPC partitions through hash, single, round-robin, or broadcast exchanges.
6. The root stage returns Arrow results to the coordinator; cells are converted to JSON and the completed result is retained in process memory.

The retained record includes structured logical, optimized, and physical plan trees, optional client session context, and completed stage/task telemetry. The Engine UI renders these structures directly rather than exposing Rust debug text. Per-operator live CPU, memory, blocked, and spill measurements remain incomplete.

The statement response remains synchronous, while internal worker tasks have explicit attempts, waiting, replay, cancellation, and cleanup. Coordinator cancellation propagates to workers; query-history persistence and asynchronous result retrieval remain incomplete.

### Target integrated query

```mermaid
sequenceDiagram
    participant U as User
    participant S as Studio
    participant D as API + DLM
    participant C as Engine coordinator
    participant W as Engine workers
    participant L as Customer lake
    U->>S: question or SQL
    S->>D: authenticated request
    alt deterministic context hit
        D-->>S: compiled answer
    else physical query required
        D->>C: SQL + catalog + identity context
        C->>C: parse, optimize, schedule
        C->>W: bounded fragments
        W->>L: direct metadata and range reads
        L-->>W: required bytes
        W-->>C: Arrow batches or partial results
        C-->>D: final result and metrics
        D-->>S: result and visualization contract
    end
```

API-to-Engine identity and Studio routing are implemented through the authenticated
bridge. Distributed scheduling, exchanges, and worker fragment execution are
locally release-qualified for the declared scope; cloud identity rotation,
multi-coordinator consistency, and cloud failure recovery remain open gates.

## Trust boundaries

| Boundary | Current enforcement | Required direction |
|---|---|---|
| Browser → Studio | Auth.js session and same-origin routes | Maintain CSRF and session controls |
| Studio → FastAPI | Proxy secret and server-created identity headers | Strip client identity headers; TLS/private ingress |
| API → databases | Configured credentials and workload identity | Least privilege and auditable rotation |
| Client → Engine HTTP | Configured client identity/role checks and TLS are implemented; deployment exposure and credential setup remain operator responsibilities | Rotation/revocation, tenant isolation, and deployment-specific end-to-end qualification |
| Engine coordinator → workers | Shared bearer token on internal exchange/task control | Workload identity, rotation, TLS, network policy |
| Engine → storage | Local filesystem access | Scoped managed/workload identity and snapshot consistency |

The metadata plane stores product configuration, semantic definitions, DLM artifacts, and operational records. The customer data plane contains analytical rows. The Live Lake Path must not silently copy customer data into Kaveon-owned persistence.

## State, memory, and consistency

| State | Scope today | Requirement |
|---|---|---|
| Session | Cookie and Studio runtime | Identity remains server asserted |
| DLM context | Metadata DB and process-local compiled contexts | Coverage and freshness are observable |
| Database pools | FastAPI process | Bounded pools and stale-connection recovery |
| Engine catalog | Coordinator-local SQLite/WAL plus process-local planning snapshot | Shared catalog authority and revision-aware invalidation for multi-coordinator consistency |
| Engine results | Bounded process-local query registry | Expiry, pagination, persistence policy, asynchronous retrieval |
| Parquet batches | Pull-based storage boundary | Preserve bounded execution end to end |
| Object metadata | Not implemented | Cache by object identity/eTag; never mix snapshots |

The Engine returns bounded and paged root results through the coordinator. A
thread-safe admission controller reserves query budgets at submission, and
local plans plus worker fragments propagate query/operator reservations into
hash aggregate and hash join. Spill, cancellation cleanup, exchange bounds,
and worker-loss recovery are locally qualified; cloud-scale soak, alerting,
multi-coordinator consistency, and backup/rollback remain release gates.

## Deployment and startup

<div align="center">
  <img src="docs/reference/kaveon-deployment-topology.svg" alt="Studio and API lead to an Engine coordinator with worker discovery and shared lake access" width="1100" />
</div>

### Engine CLI

```text
kaveon --server http://coordinator:8080 --catalog kaveon --schema default
kaveon --server http://coordinator:8080 --execute "SELECT COUNT(*) FROM orders"
kaveon --local --data-dir <path>
kaveon --local --config <catalog-config>
```

The CLI is a thin coordinator client by default. It supports interactive and one-shot execution, request-scoped catalog/schema/user context, client source and tags, configurable timeout, and table/CSV/TSV/JSON output. HTTPS uses Rustls. Local embedded execution is available only with explicit `--local`; in that mode auto-discovery scans immediate `*.parquet` files and immediate child directories containing `_delta_log`, where one Parquet file or one Delta directory becomes one table.

### Engine server

```text
kaveon-server [config.toml]
```

1. Load `/etc/kaveon/config.toml` by default.
2. Overlay `KAVEON_*` environment variables.
3. Open/migrate the durable native catalog, idempotently bootstrap configured discovery, and reconstruct the active planning snapshot.
4. Initialize node and cluster state.
5. Workers start heartbeats to the coordinator.
6. Bind Axum to `0.0.0.0:<http_port>`; default `8080`.

Docker declares one coordinator and two workers. Workers advertise routable service URIs, receive versioned fragment tasks, and exchange typed Arrow IPC partitions after scanning disjoint Parquet row groups or Delta active files. The coordinator schedules partial/final aggregates, distributed Sort/TopN, and repartitioned/broadcast joins. KaveonDB metadata uses its configured governed object-store/volume backend; customer data is mounted separately and starts empty unless explicitly provided.

## Quality invariants

| Attribute | Invariant |
|---|---|
| Correctness | Optimization may read extra data but never omit valid rows |
| Determinism | A DLM context hit is traceable and uses no hosted model |
| Memory | Execution is batch-at-a-time and every buffering layer acquires explicit bounds |
| Security | Browsers cannot assert trusted identity; unsupported storage features fail closed |
| Portability | Local, MinIO, ADLS Gen2, and S3 share logical query and result contracts |
| Observability | Query IDs connect planning, scan, execution, and response metrics |
| Reproducibility | Benchmarks pin dependencies, checksums, resources, SQL, cache state, and result hashes |

Performance claims must name dataset, hardware, version, cache state, concurrency, and date. A local bind mount proves semantics, not cloud I/O performance.

## Delivery topology

| Horizon | Engine capability |
|---|---|
| **Locally release-qualified** | Local Parquet/Delta/Iceberg, ADLS Gen2 Parquet/Delta reader paths, optimizer, bounded analytical operators, KaveonDB catalog, remote CLI, distributed fragments/exchanges/retry/cancellation, security, cache, pressure, soak, and differential evidence |
| **Cloud qualification** | Iceberg ADLS qualification, S3 live-bucket qualification, workload-identity rotation, node/disk failure, sustained soak, backup/restore, upgrade/rollback, and multi-coordinator consistency |
| **Next capability work** | Broader Delta protocol support, schema evolution, deletion vectors, time travel, cost-based join planning, dynamic filtering, and richer operator telemetry |
| **Post-launch direction** | Cross-source federation, catalog-service adapters, optimized ingest, SIMD/JIT candidates, and broader lake-format protocol support |

## Architectural decisions

| Decision | Reason |
|---|---|
| Own the Rust Engine | Control the hot path, roadmap, performance, and intellectual property |
| Arrow `RecordBatch` boundary | Standard columnar memory and vectorized batch execution |
| Live Lake Path by default | Query customer-owned lake data without mandatory movement |
| Optimized ingest opt-in | Rewriting is explicit and remains in customer storage |
| Deterministic DLM | No hallucination, hosted-model dependency, or per-question model cost |
| Catalog/schema/table hierarchy | Multi-source identity independent of physical location |
| Modular monorepo | Kaveon Intelligence connects three pillars that evolve independently but ship as one governed product |

## Known architectural debt

- Python bindings remain a scaffold; Studio/FastAPI identity reaches native Engine routes through the authenticated bridge, while broader tenant and cloud identity qualification remains open.
- Catalog source records and their published Engine definitions must remain consistent when a source is renamed or rebound.
- ADLS Gen2 Parquet/Delta reads are executable and qualified for their declared paths. S3 reads are implemented through the shared object-store reader but remain unqualified; Iceberg is locally qualified but has no completed ADLS/AKS qualification. Broader Delta/Iceberg protocol semantics remain unsupported.
- Aggregate/join spill, coordinator admission, bounded exchanges, retries, cancellation, and paged delivery are implemented and locally qualified; dynamic filtering, cost-based optimization breadth, and full live operator telemetry remain bounded work.
- Engine statement HTTP has authenticated identity, role checks, quotas, and bounded resource groups in the qualified local path; TLS, workload-identity rotation, and adversarial cloud deployment evidence remain open.
- Query history and result retrieval remain bounded and coordinator-scoped; durable multi-coordinator history is not claimed.
- Multi-coordinator metadata requires a qualified shared transactional catalog service; the current KaveonDB snapshot authority is intentionally single-coordinator.
- Docker data mounts must be configured explicitly, and readiness does not validate every registered table snapshot.
- The shipping application uses legacy SQL passthrough during Engine integration.

## Repository topology

```text
Kaveon/
├── studio/                  Kaveon Studio · Next.js
├── api/                     FastAPI services and Kaveon DLM
├── engine/                  Rust workspace, CLI, server, Docker topology
│   ├── crates/core/         shared contracts and catalog
│   ├── crates/storage/      physical lake and file reads
│   ├── crates/sql/          SQL → logical plan
│   ├── crates/optim/        logical rewrites
│   ├── crates/exec/         vectorized operators
│   ├── crates/server/       HTTP and node discovery
│   ├── crates/cli/          interactive SQL shell
│   └── crates/python/       Python binding scaffold
├── packages/                shared packages
├── docs/                    guides, diagrams, papers, and decisions
├── infra/                   deployment infrastructure
├── scripts/                 repository and operational automation
└── demo/                    reproducible demonstration assets
```

Root files are reserved for cross-cutting entry points: README, architecture, status, contribution/license policy, workspace manifests, and top-level orchestration. Component-specific configuration and documentation belong beside their component or under `docs/`. Files must not be moved or removed until references, build manifests, CI workflows, deployment configuration, and runtime entry points prove the change safe.

## Related documents

- [Product strategy](docs/product-strategy.md)
- [Current status](STATUS.md)
- [Engineering contracts](HANDSHAKE.md)
- [DLM white paper](docs/whitepaper-dlm.md)
- [Deployment guide](DEPLOYMENT.md)
- [Data-source guide](docs/guides/data-sources.md)
