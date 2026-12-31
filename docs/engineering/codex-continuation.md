# Codex continuation brief

**Written:** 2026-09-04 America/Los_Angeles (the "latest delivered state", Azure and validation sections below are that day's record)  
**Gate status revised:** 2026-10-12, see "Honest open gates"
**Branch:** `dev`  
**Repository:** `PruthviProdduturi/Kaveon`

> **Historical handoff.** This brief records an earlier cloud migration
> snapshot and is not a current deployment authority. Every cloud resource,
> PostgreSQL, retirement, and benchmark statement below is historical and
> must not be treated as present state. Verify the active KaveonDB profile and
> current deployment evidence before operating any environment.

## Historical handoff snapshot - 2026-10-05

### Historical performance lane snapshot — 2026-10-12

Codex owns the Kaveon-versus-Trino qualification lane while Claude owns the
PostgreSQL retirement lane. The local Engine is healthy and the current
release evidence is 334 server tests, 247 execution tests (four ignored by
design), 111 SQL tests, and a five-worker native soak with 696 exact-result
queries and zero failures. The soak report is
`docs/qualification/engine-soak-2026-10-12.md`. These are local qualification
results; AKS storage, TLS, network policy, node-drain and cloud resource
limits remain separate gates.

The personal subscription currently has Container Apps, ACR, Key Vault,
storage, and PostgreSQL in `kaveon-rg`, but no AKS cluster and no Trino
reference deployment. The required six-round resource-matched comparison
therefore cannot be rerun yet. The last valid cross-engine result remains
1.45x Kaveon throughput versus Trino on the five completed rounds; the 1.90x
target is still open. Historical ClickBench throughput with admission
rejections is not eligible evidence for that claim.

The local PostgreSQL retirement gate is verified. The read-only verifier
`scripts/verify-local-postgresql-retirement.ps1` passed with KaveonDB healthy,
all 16 authority families available, the Windows PostgreSQL service stopped,
and zero listeners on ports 5432 and 5433. This is a local retirement result;
it is not evidence that the personal Azure deployment has been cut over.

Local evidence on `dev`:

- `fc92e13f` documents the PostgreSQL-free native local profile.
- `cargo test -p kaveon-server --bin kaveon-server --no-fail-fast`: 334 passed.
- `cargo test -p kaveon-exec --lib`: 247 passed, 4 ignored.
- `cargo test -p kaveon-sql --lib`: 111 passed.
- `python -m unittest scripts.test_local_kavedb -v`: 4 passed.
- `node scripts/validate-docs.mjs` and `git diff --check` passed.

> **Historical cloud-state snapshot.** The following values were captured when
> this continuation record was written. They are provenance, not a live status
> assertion; verify the current subscription and deployment before any cloud
> operation.

The personal Azure environment remains intentionally preserved. In subscription
`<subscription-id>`, resource group `kaveon-rg` (West US 2),
PostgreSQL Flexible Server `kaveon-db` is Ready (Standard_B1ms, 64 GiB), and
the active Container Apps API still reports PostgreSQL metadata authority,
retirement mode disabled, and no product-storage cutover. ADLS Gen2 account
`kaveonlake` is HNS-enabled with `backups`, `opensource`, and `product`
containers. No cloud cutover, write fence, or deletion has been performed.
No Trino reference deployment exists in this subscription, so no performance
superiority claim is currently supported.

### Next safe execution order

1. Preserve and verify the cloud PostgreSQL backup/snapshot and ADLS inventory.
2. Run the live 16-family replay and reconciliation, writing immutable reports
   and durable checkpoints to ADLS.
3. Complete shadow-read parity for roles and visibility, drain the outbox,
   fence writes, and record the final watermark.
4. Rehearse restart with PostgreSQL unavailable, backup/restore, and rollback.
5. Run the final retirement evidence validator. Only a passing report permits
   cloud cutover; retain PostgreSQL and its rollback snapshot through the
   agreed recovery window.
6. Provision a resource-matched Trino reference before making a performance
   claim. The qualification metric is successful exact-result QPS at
   concurrency 4 on the fixed 12-query corpus, six alternating rounds, the
   same data, hardware, version, and cache policy, with zero errors and exact
   result hashes. The gate requires at least 1.90x Kaveon/Trino; the current
   report is pending rather than qualified.

### Resume commands

```powershell
git switch dev
git pull origin dev
powershell -ExecutionPolicy Bypass -File .\scripts\verify-local-postgresql-retirement.ps1
az account set --subscription <subscription-id>
az postgres flexible-server show -g kaveon-rg -n kaveon-db -o table
az containerapp show -g kaveon-rg -n kaveon-api --query "{revision:properties.latestRevisionName,env:properties.template.containers[0].env}" -o json
az storage container list --account-name kaveonlake --auth-mode login -o table
```

Read `docs/engineering/postgresql-retirement.md` before any cloud write or
scale operation. The local verifier is fail-closed and does not authorize
cloud retirement.

This is the durable Engineer 2 continuation record. Read `HANDSHAKE.md` first on every machine, then this file. `HANDSHAKE.md` is now a short contract: it carries the source-of-truth map, the collaboration rules, and an `Open requests` worklist of live cross-owner asks. It is **not** a log, and appending a session note or a status row to it is the one thing it asks you not to do -- qualification evidence goes under `docs/qualification/` and into the relevant tracker, durable decisions into `docs/engineering/decision-log.md`. The append-only coordination history that this document's older sections call the "HANDSHAKE Log" was archived to `docs/archive/handshake-history.md` by `485567a0` and is frozen; where those sections cite a HANDSHAKE Log row as evidence, read it there. `engine/DISTRIBUTED_EXECUTION_STATUS.md` remains the reviewed distributed-engine capability snapshot. Never store credentials, tokens, connection strings, or user data here.

## Product boundary

Kaveon is one platform with three cooperating pillars:

- Kaveon Engine: distributed vectorized SQL over customer-controlled lake storage.
- Kaveon DLM: deterministic Data Language Model that compiles governed dataset context into SQL without requiring a hosted LLM.
- Kaveon Studio: Ask, SQL Lab, dashboards, administration, and operational surfaces.

Studio Data Sources owns the user-facing connection lifecycle. In the current
native profile, KaveonDB is the product/catalog authority and the Engine native
catalog is the analytical source authority; they are connected through the
revision-aware bridge. Engine workers execute coordinator-resolved immutable
source URIs and do not independently reinterpret Studio metadata. The older
PostgreSQL registry wording in this historical brief describes the superseded
migration snapshot only.

## Required session start

```powershell
git switch dev
git pull origin dev
Get-Content HANDSHAKE.md
Get-Content docs/engineering/codex-continuation.md
git status --short
```

The working tree is shared when Claude and Codex use the same machine. Do not reset, restore, or overwrite unfamiliar changes. Claude may commit while Codex is validating; fetch and rebase immediately before pushing.

## Latest delivered state

- `22e7d8d`: reconciled SQL coverage commit after rebase. It includes Claude's SQL work and the first combined memory/ADLS foundations because those changes shared files before Claude committed.
- `62569ed`: bounded Engine cloud execution, Engine documentation, Docs/About polish, Catalog Sources error-state correction, and SQL integration repairs.
- `e2ccb8a`: newer Docs header correction from Claude; deployed after `62569ed`.
- `bd41410`: made the production catalog migration independent of `pgcrypto` and ordered the additive Engine control-plane table before legacy-table reconciliation.
- `origin/dev` was `bd41410` when this brief was last verified. Always treat `origin/dev` as authoritative.

Verified on the combined tree before the final rebase:

- 218 Rust workspace tests passed with zero failures.
- `cargo clippy --workspace --all-targets -- -D warnings` passed.
- `node scripts/validate-docs.mjs` passed: 46 Markdown files, 30 routes, 8 SVGs.
- `studio/npm run type-check` passed.
- GitHub Engine workflow passed for `62569ed`.
- GitHub Deploy passed for `62569ed` and the newer `e2ccb8a`; Vercel is deployed.

Windows may warn that Cargo incremental hard links are unavailable and copy files instead. That is an environment warning, not a Rust lint failure.

## Engine runtime completed in this round

### Memory

- `MemoryAdmissionController` atomically reserves a complete query budget against a process ceiling and releases it through RAII.
- Server settings:
  - `KAVEON_DEFAULT_QUERY_MEMORY_LIMIT_BYTES` controls the ordinary statement budget; `KAVEON_QUERY_MEMORY_LIMIT_BYTES` is its hard ceiling (512 MiB by default).
  - `KAVEON_MEMORY_ADMISSION_LIMIT_BYTES`, default 4 GiB.
- Coordinator statement submission queued a statement whose budget does not fit on arrival since 2026-09-17 (`KAVEON_MEMORY_ADMISSION_QUEUE`, default 64, `KAVEON_MEMORY_ADMISSION_WAIT_SECONDS`, default 60; per request `settings.admission_wait_seconds`); HTTP 429 `MEMORY_ADMISSION_REJECTED` is returned only when the queue is full on arrival, the request asked not to wait, or the wait expired, and carries `admission_wait_ms`. Before that date the coordinator refused on arrival. Workers queue tasks the same way. Every node also answers to its cgroup limit through the process memory guard (`KAVEON_PROCESS_MEMORY_LIMIT_BYTES` overrides; headroom max(256 MiB, 15 %)).
- Coordinator-local physical plans propagate a `QueryMemoryPool` into hash aggregate and hash join.
- Worker fragments create bounded task pools and propagate accounts into partial/single hash aggregate and hash join.
- Aggregate group/distinct state and join input/index/output growth are accounted and fail closed at the limit.
- Embedded compatibility constructors remain available without accounts, so the server is bounded but arbitrary library embeddings are not universally bounded.

### ADLS Gen2

- `AdlsParquetReader` accepts canonical `abfss://container@account.dfs.core.windows.net/path` locations.
- Authentication uses `object_store::azure::MicrosoftAzureBuilder` with environment/workload identity by default and explicit Azure CLI mode for development.
- Parquet metadata and selected ranges are read asynchronously through `ParquetObjectReader`.
- Strict projection, predicate validation, row-group pruning, deterministic `ScanPartition`, and scan metrics reuse the local Parquet contracts.
- A bounded-channel synchronous adapter implements `BatchSource` for the existing execution pipeline without unsafe code.
- Coordinator-local planning and worker fragment execution select the ADLS reader for Parquet `abfss://` sources.
- As of 2026-09-04 cloud Delta-log replay was not implemented; since then Delta (JSON commits and v1 checkpoints) and Iceberg read from ADLS Gen2 through the shared object-store snapshot code (`storage/src/delta_snapshot.rs`, `iceberg_reader.rs`), and S3 goes through the same reader without a qualification run.

### SQL reconciliation

- Decimal128 reference/type mismatches and strict Clippy issues were corrected.
- Local semi/anti joins use `SemiJoinOperator` for IN/NOT IN/EXISTS/NOT EXISTS planning.
- Distributed semi/anti joins were explicitly unsupported on 2026-09-04; since `b1f190f` (2026-09-16) the subquery side broadcasts into the probe stage.
- Distributed `SUM(DISTINCT)` and `AVG(DISTINCT)` fall back locally because the fragment aggregate contract does not encode those distinct states. Never remove this guard until the wire contract preserves semantics.

## Documentation and UI completed

- Engine documentation: `docs/engine/`.
- Memory reference: `docs/reference/engine-memory-management.md`.
- Mirrored Studio routes under `/docs/engine/*` and `/docs/memory`.
- About Features has an explicit fixed-header scroll offset.
- Docs use the same public header family as About and a wider desktop grid.
- About logo hover background is explicitly transparent.
- Catalog Sources no longer renders the zero-source empty state when its API load failed.

## Azure and deployment state

Personal subscription:

```text
Subscription: <subscription-id>
Resource group: kaveon-rg
ACR: kaveonacr.azurecr.io
Container Apps environment: kaveon-env
API: kaveon-api
PostgreSQL: kaveon-db
Migration job: none; the obsolete `kaveon-migrate` job was removed
```

The Azure CLI context can be changed by another concurrent shell. Always scope the subscription in the same command sequence before Azure operations:

```powershell
az account set --subscription <subscription-id>
```

Engine ACR build `ccc2` succeeded. It built from the public Git context to avoid traversing roughly 24 GiB of local ignored Cargo targets:

```powershell
az acr task show-run --registry kaveonacr --run-id ccc2 -o table
az acr repository show-tags --name kaveonacr --repository kaveon-engine -o table
```

Published tags `62569ed` and `latest` resolve to:

```text
sha256:04bcf399d7e365934f37a026002947c01896defb4b73acb28879ebf595ab3484
```

The digest was pulled and started locally. `/health` returned HTTP 200 with Engine `0.1.0`, and `/v1/node` returned HTTP 200 with coordinator identity and measured RSS. `/ready` correctly returned not ready because the isolated smoke container had no catalog. The disposable smoke container was removed.

## Production Catalog Sources incident — closed

Azure API logs proved that `kaveonmeta` lacked `catalog_sources`. Commit `bd41410` removed the unnecessary `pgcrypto` dependency and made this additive control-plane table the first PostgreSQL schema operation, preventing unrelated legacy-table drift from blocking it. The production schema was applied through the API's managed-identity database path. An authenticated `GET /api/v1/catalog-sources` now returns HTTP 200 and `{ "success": true, "catalogSources": [] }`.

The obsolete `kaveon-migrate` Container Apps job and `kaveon-migrate` ACR repository were removed. The legacy image embedded database credentials and targeted the wrong destination database, so it must never be restored or rerun. The exposed Azure PostgreSQL administrator password was rotated and the replacement stored as `postgres-admin-password` in `kaveon-kv`; the API remained healthy because it uses managed identity. The separately embedded legacy Neon credential cannot be rotated from Azure and must be rotated or revoked in Neon before considering the incident fully contained outside Kaveon's Azure boundary. Never copy either credential into source, logs, issues, or this brief.

## Historical open gates at the snapshot

Status on 2026-09-17 of the ten gates listed on 2026-09-04 (evidence in the HANDSHAKE Log and under `docs/qualification/`):

1. Partitioned hash-aggregate spill: done (`PartitionedHashAggregate`, 2026-09-08); grouped partials now flush to the exchange on pressure (`c087ff9`) and the final stage is a hybrid merge that spills sub-partitions (`3411cf7`); skew qualification open.
2. Partitioned hash-join spill and exact-statistics broadcast choice: done (`PartitionedHashJoin`, `optim/src/statistics.rs`); skew handling open.
3. Cloud Delta log and checkpoint replay over ADLS Gen2: done (v1 checkpoints; protocol v2 features refused by name).
4. ADLS correctness and throughput with workload identity: done on the AKS cluster (2026-09-08 onward; ClickBench and the scale suite read ADLS objects).
5. Admission queues and resource groups: done (resource groups with the early-September security work; the FIFO memory admission queue 2026-09-17, not yet measured on the cluster).
6. Streaming exchange output: done (`aaaffdd`, `427b166`); paged root results: done (`result_delivery: "paged"`); consumers decode batches during download using a replayable spool. Sustained pipeline backpressure remains open.
7. Distributed semi/anti joins: done (`b1f190f`); distributed SUM/AVG DISTINCT still fall back locally, open.
8. AKS fault, concurrency and pressure qualification: done on three workers (2026-09-10 gate); five workers, skew and a sustained soak open; comparative performance: three tiers running, no tier has completed its declared rounds (`docs/qualification/benchmark-program.md`).
9. Source registry to Engine catalog bridge: done (`POST /api/v1/catalog-sources/{id}/engine-sync`).
10. Versioned production metadata migrations: superseded by the PostgreSQL retirement program (`postgresql-retirement.md`); **at this historical snapshot** PostgreSQL was still the live authority. The current native profile is KaveonDB-first; verify present deployment evidence before treating this historical gate as active.

Do not call Kaveon Trino-class or cloud-production-ready until the relevant
gates have measured evidence. The Engine is publicly available for its
locally qualified Docker scope; comparative claims and cloud production
readiness still require the evidence listed in the release gate tracker.

## Historical next execution order (2026-09-04, retained for provenance)

The list below is the 2026-09-04 order; items 3 to 5 are done as recorded above, and the current order is the "Continuation point" in `engine/DISTRIBUTED_EXECUTION_STATUS.md`.

1. Rotate or revoke the exposed legacy Neon database credential in Neon.
2. Implement versioned production metadata migrations instead of replaying the monolithic setup schema.
3. Implement aggregate spill with deterministic hash partitions and recursive merge tests under tiny memory limits.
4. Implement grace hash-join spill with inner/outer correctness, null/duplicate semantics, skew limits, and cleanup tests.
5. Add ADLS integration tests against a real container, then cloud Delta log/checkpoint support.
6. Build the five-worker AKS test topology only after image and identity validation.
7. Run correctness first, then throughput/concurrency comparisons against Trino with dataset, hardware, cache state, version, and query corpus recorded.

## Standard validation

```powershell
Push-Location engine
cargo fmt --all -- --check
cargo test --workspace --no-fail-fast
cargo clippy --workspace --all-targets -- -D warnings
Pop-Location

node scripts/validate-docs.mjs
Push-Location studio
npm run type-check
Pop-Location
git diff --check
```

Before pushing:

```powershell
git pull --rebase origin dev
Get-Content HANDSHAKE.md
git push origin dev
```

Commit prefixes are `feat:`, `fix:`, `test:`, or `perf:`. Commit bodies explain why. Never add `Co-Authored-By`. No dead code, magic numbers, commented-out blocks, unsafe without documented necessity, or TODOs without issue numbers.
