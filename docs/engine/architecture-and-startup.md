# Engine architecture and startup

## Runtime

The coordinator accepts SQL, resolves catalog objects, binds the statement
against the catalog, builds logical and physical plans, creates a validated
stage DAG, serializes versioned executable fragments, assigns tasks, and
collects the root result. Workers advertise routable addresses, execute
fragments over Arrow `RecordBatch` streams on several threads, publish bounded
Arrow IPC exchange chunks, and report measured task results. The receiving
worker currently stores a complete exchange payload before decoding it; direct
streaming into the consumer is still coming soon.

```text
CLI / Studio and DLM through the API bridge
             |
Coordinator: catalog -> SQL -> binder -> optimizer -> stages -> scheduler
             |  admission queue, result cache, query history
             v
Workers: scan lanes -> vector operators -> bounded Arrow exchange -> result
             |
Parquet, supported Delta and Iceberg snapshots on local disk;
one live ADLS read verified; S3 not qualified
```

## Crates

| Crate | Responsibility |
|---|---|
| `core` | Errors, expressions, plans, operators, fragments, exchange, telemetry, memory (query pools, admission queue, process guard), and catalog contracts |
| `storage` | Streaming Parquet, Delta and Iceberg readers on local disk and object stores, pruning, decoder lanes, metrics, deterministic splits, the ADLS conditional commit for the product store |
| `exec` | Vectorized operators: columnar hash aggregate, flushing partials, hybrid final merge, DISTINCT, joins, semi/anti joins, set operations, window, Sort/TopN, partitioned spill, local parallelism |
| `sql` / `optim` | Parsing and logical planning; the binder (`kaveon_optim::binder`), filter pushdown, projection and join pruning, exact-statistics broadcast choice |
| `catalog` | Durable SQLite/WAL definitions, schemas, revisions, lifecycle, audit, and the product manifest |
| `server` | Coordinator/worker APIs, security, scheduler, fragments, exchange stores and spools, result store and cache, per-request settings, lifecycle, the Engine UI, the TPC-H coverage gate and the differential sweep as tests |
| `cli` | Remote-first interactive/one-shot client; explicit embedded local mode (`--local`), which plans without the binder |
| `python` | PyO3 scaffold (19 lines); not used by the platform, which reaches the Engine over HTTPS |

## Startup and boundaries

Server startup loads configuration (`/etc/kaveon/config.toml` or the first
argument; environment overrides, see the [settings reference](settings.md)),
reads the container's cgroup memory limit, migrates the native catalog,
reconstructs the planning snapshot, initializes cluster/lifecycle/exchange
state and the result cache, and binds HTTP or HTTPS. Readiness on the
coordinator requires usable catalog state; worker readiness proves process
health only. Docker Compose supplies one coordinator, two workers, a shared
exchange token, and persistent coordinator metadata. The current Helm chart
(`infra/helm/kaveon-engine`) defaults to one coordinator and four workers,
with TLS, `KAVEON_SECURITY_JSON`, workload identity configuration, and
per-role memory and exchange budgets. The public [qualification summary](qualification-evidence.md) states the
current evidence boundary. Chart defaults, installation-specific values, and
qualification results are separate facts.

Studio and FastAPI reach the Engine through the API's HTTPS bridge
(`KAVEON_ENGINE_URL`, `api/services/engine_bridge.py`). When configured, the
bridge forwards the authenticated principal and role for SQL Lab statements,
DLM context builds, catalog registration, and the Engine console. The API-to-
Engine authentication and TLS must be configured for each installation. Root
results are materialized inline unless the client requests paged delivery. Engine authentication and TLS are
implemented; credential rotation, tenant isolation, row/column policies,
multi-coordinator metadata consistency, and cloud recovery require separate
qualification.

The Engine catalog described here is coordinator-local SQLite/WAL metadata.
KaveonDB is the separate transaction authority for product records such as
datasets, charts, and dashboards. The Engine catalog is not an active-active
product-state database.
