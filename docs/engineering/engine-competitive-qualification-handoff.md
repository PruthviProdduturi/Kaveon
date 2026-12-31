# Engine competitive qualification handoff

Updated: 2026-12-30

## Objective

Qualify Kaveon Engine against Trino and Fabric Warehouse on declared workloads. Require exact result, schema, and error compatibility; compare matched cold and warm latency, throughput, failures, and resource use. Keep performance claims scoped to the workloads and environments actually measured.

## Verified local 504M-row evidence

All listed runs use the same Delta snapshot version 1 manifest (`bf03a15cb76b359738f69012a010a3a434a3fd2ecfb1eba66036e3083d7bde92`), pinned Trino 483, four Kaveon workers, and matched aggregate limits of 4 CPU / 8 GiB. Every completed run below passed exact result and schema comparison on the distributed Engine path. “Cold” means verified guest page-cache eviction on a shared Docker volume; Docker Desktop host, filesystem, and device caches were not controlled.

| Shape | Kaveon warm | Trino warm | Kaveon guest-cache-evicted | Trino guest-cache-evicted |
|---|---:|---:|---:|---:|
| `sum_by_country` pooled two campaigns | 1.357 s | 1.729 s | 1.654 s | 1.816 s |
| `sum_by_surface` | 1.048 s | 1.320 s | 1.286 s | 1.360 s |
| `F03` filtered country rollup | 1.162 s | 1.667 s | 1.595 s | 1.537 s |
| `sum_by_pair` country/industry TopN | 3.224 s | 8.695 s | 3.949 s | 8.421 s |
| exact `COUNT(DISTINCT user_id)` | 7.318 s | 13.750 s | 7.795 s | 12.254 s |
| `Y05` event-date rollup | 0.842 s | 1.287 s | 1.043 s | 1.355 s |
| `F08` Chat/license aggregation | 0.488 s | 0.477 s | 0.547 s | 0.474 s |
| `F08` with 1 KiB Parquet buffer | 0.495 s | 0.479 s | 0.535 s | 0.473 s |

The evidence is mixed by shape. Kaveon leads on the first six listed comparisons, with `F03` slightly slower on guest-cache-evicted runs. `F08` remains slower; 1 KiB reduced compressed bytes read from 205.7 MB to 113.0 MB but did not close its latency gap. These results do not establish general superiority for either engine.

Candidate image: `kaveon-engine:arrow60-adaptive-narrow-20261209`, digest `sha256:4d4152ca0be55d56f91a434b08145803d2e23c369fc98efa148a9627826ee2cc`. It is an isolated local image, not integrated, published, or deployed.

Receipts and detailed local ledger are currently under `C:/temp/kaveon-arrow60-post-topn-504m-20261209/` and `C:/temp/kaveon-char-union-isolated-20261208/engine/audit/local-engine-evidence.md`. Those paths belong to the previous machine and will not be present after a fresh Git clone; preserve/copy them separately if raw reports are needed.

## Validation already completed on the isolated candidate

- Full `cargo test --workspace --all-targets -j 1` passed before the adaptive narrow-projection buffer tweak.
- `cargo fmt --all -- --check`, workspace Clippy with `-D warnings`, Windows server release build, Linux container build, and container health/readiness smoke passed before that final tweak.
- After the buffer tweak, the storage crate suite passed (199 passed, 3 ignored), its focused test passed, formatting passed, and the listed 504M comparisons passed.
- The full workspace suite and release checks have not been rerun after the buffer tweak on the candidate as a whole.

## Open work, in order

1. Finish the `F08` buffer/parallelism investigation. The attempted 4-way fanout repeat is incomplete after Docker Desktop restarted; its report must not be treated as evidence.
2. Reconcile the isolated candidate and local changes against current `origin/dev`; inspect conflicts and preserve all work before any branch movement.
3. Run the required Engine CI gates on the reconciled tree: compatibility tracker and qualification unittests, format, Clippy, serial release workspace tests, server release tests, then container/CLI workflows.
4. Integrate the adaptive buffer and TopN fixes only after reviewing their exact diffs and rerunning the full gates.
5. Expand exact SQL/client compatibility coverage, including error behavior; qualify joins, windows, high-cardinality aggregation, concurrency, worker loss, cancellation, federation, and Fabric transaction workflows.
6. Repeat matched 504M and mixed-load tests with stable cache methodology, then qualify cloud/ADLS storage and production recovery/security gates before making broad ship claims.

## Initial checkpoint state (historical)

- Local branch: `dev` at `1d0c18278b9cd802570f6005dd7d2799bc53f5b2`.
- Fetched `origin/dev`: `0aade22e33500837559432a637acb22be5ce9a76`; local branch is 0 ahead and 118 commits behind.
- Worktree has about 150 modified tracked files, 49 additional untracked source/doc files, plus 1,280 untracked generated files under root `qualification-lake/`.
- Do not stage the generated `qualification-lake/` data. Preserve the existing dirty worktree, reconcile source changes on top of current `origin/dev`, review for secrets, run gates, then push and merge only after checks pass.
- No source changes have been pushed or merged by this handoff update.

## Checkpoint creation — 2026-12-30 (historical)

- The full source/documentation snapshot is committed as `ca965e226f9d206fc822ee2f831367d00a825dd1` on `codex/engine-qualification-handoff-20261230`, and that branch is pushed to `origin`.
- Draft PR: https://github.com/PruthviProdduturi/Kaveon/pull/62. It is currently marked conflicting against `dev`; a local merge trial found conflicts in product docs, Engine server and qualification code, Helm charts, and Studio docs. The trial was aborted, leaving the pushed checkpoint intact.
- GitHub currently reports no checks for the draft PR. The complete workspace and release gates still need to be rerun after reconciling against current `dev`.
- Sanitized machine-readable receipts are tracked in `docs/engineering/evidence/engine-504m-local-receipts-2026-12-09.json`. They retain run IDs, SQL, exact result hashes, per-sample timings, image digests, resource limits, fixture manifest hashes, and validation flags while omitting local filesystem paths. The original detailed ledger and raw reports remain under `C:/temp`; they are optional for the handoff. The 504M fixture/data mirror is machine-local and excluded from Git; restore it from the authorized source or regenerate it before rerunning the workload.
- The worktree is clean after pushing the snapshot. No merge to `dev` has happened yet.

## Latest continuation status — 2026-12-30

- Work is on the personal GitHub remote `PruthviProdduturi/Kaveon`, branch `codex/engine-qualification-handoff-20261230`. No work Azure account or Azure resource was used.
- The branch was reconciled with `origin/dev` in merge commit `b9fbd67d5`, then pushed. PR #62 is open and marked ready for review. A Trino response-shape fix is in `9a852c3b4`; Clippy cleanup is in `a7c80043c`.
- Local evidence after reconciliation: 110 Trino-focused Rust tests passed; 104 qualification Python tests passed; workspace Clippy and formatting passed; documentation validation passed (128 Markdown files, 54 routes, 10 SVGs). GitHub CI passed API, web, Helm, and secret scan on the latest pushed commit.
- The latest Engine CI run failed one Linux storage test, not a result comparison: buffered mmap reads count bytes fetched into the buffer, while the old assertion counted only the bytes consumed by the caller (1058 observed versus 28 expected). The output bytes were correct. The assertion is being updated to check the buffer prefetch plus the explicit 12-byte range; the Linux-only test still needs a green CI run.
- The full Docker/Trino client contract workflow was still running at the last check. Merge to `dev` is pending a green Engine run and completion of that workflow; Engine build/release jobs were skipped after the test failure.
- Studio's “Reading compiled context” label is a pending read, not proof an artifact was deleted. The affected reads are `GET /api/v1/dlm/coverage` and `GET /api/v1/datasets/{id}/dlm`. The dataset hook had no timeout and treated non-404 failures as “not built.” Local changes now add a 15-second timeout, a retry action, and a separate unavailable state; a last successfully read artifact stays visible during refresh or a transient failure. Verify the actual personal deployment's Network response before regenerating any dataset; no personal deployment credentials or URL were available in this handoff session.
- Compiled context persistence is split: KaveonDB owns dataset, definition, and ready-run records; a run points to an immutable artifact object in ADLS (or the persistent product volume in local Docker). Lake table files alone do not include DLM context. A read returning HTTP 500 is an operational failure, not a valid “no context” result.
- Local Docker inspection found 10 dataset, 10 definition, and 10 run records, but each current ready run pointed to an absent artifact version in the configured persistent volume. Other DLM object versions existed for some IDs but did not match the run records' referenced versions. This proves the local product-record and artifact copies are out of sync; it does not establish the personal deployment's state. Before claiming DLM state was migrated, reconcile or regenerate the artifacts against their current KaveonDB definitions and verify each run's path and SHA-256.
- A local force-generation pilot for dataset 15 was invoked outside an authenticated request context. Artifact publication wrote an unreferenced immutable `v5` object, then KaveonDB correctly rejected the run transaction because the test invocation lacked the caller's Entra principal. The existing run record was unchanged; the normal authenticated generation path skips occupied orphan versions. Do not reuse the diagnostic identity for a repair run.
- Current closure: finish local type/format checks, push the Linux assertion and loading-state fix to the personal GitHub branch, rerun CI, confirm the container stock-Trino contract, then merge PR #62 into `dev`. Keep the 504M evidence scoped to the exact local workload; the broad comparison goal remains open.
