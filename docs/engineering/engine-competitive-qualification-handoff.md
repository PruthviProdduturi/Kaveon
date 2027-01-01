# Engine competitive qualification handoff

- **504M worker-loss recovery — January 1, 2027 local.** After fixing the qualification runner so its statement POST uses the full query timeout independently of the 60-second live-query discovery window, three consecutive runs on a pinned current-source image completed the grouped 504M Delta query after `worker-1` was stopped. Every result and schema matched exactly (50 rows); stage 0 partition 0 retried once on `worker-2`; the restarted cluster returned both workers healthy; exchange activity was observed and no exchange/spill files remained. Receipt: `docs/engineering/evidence/worker-loss-504m-current-source-2027-01-01.json`. This is repeated local fault-injection evidence, not broad endurance or production reliability qualification.

- **Full Trino SQL replay — January 1, 2027 local.** Three rounds against local Trino 483 compared 859 deterministic cases per round (2,577 comparisons): 2,574 exact and three mismatches. The same single case failed each round: `SELECT 1 + 'text' AS value`; Trino returned `TYPE_MISMATCH` / `USER_ERROR` / 58 while Kaveon returned `GENERIC_INTERNAL_ERROR` / `INTERNAL_ERROR` / 65536. Signature probes reported 701 exact examples, 22 contracted invariants, zero failed probes, and 85 unprobed signatures. This is a bounded local replay, not 100% SQL compatibility. Compact receipt: `docs/engineering/evidence/trino-sql-full-replay-current-source-2027-01-01.json`; raw report remains local under ignored `tmp/`.

- **Type-mismatch fix — January 1, 2027 local.** The distributed worker classifier now recognizes the actual `execution:` wrapper emitted for arithmetic operand mismatches, in addition to the legacy `execution error:` envelope. Formatting and the focused server regression test pass. End-to-end differential confirmation is pending: both Docker image build attempts stopped at Cargo dependency downloads because `static.crates.io` TLS handshakes failed inside the builder.

Updated January 1, 2027

## Resume from dev

Use the personal repository and local Docker. The active comparison is Trino 483. Fabric is deferred. Keep raw qualification reports local under ignored `tmp/`; check in compact receipts and conclusions only. PR #62 has merged. Earlier candidate notes below are historical.

- **Current-source 504M mixed-load run — January 1, 2027 local.** Built the Linux release server and CLI from clean `dev` commit `8572c468617358ae986463a6bfb60a4f4199450a` with Rust 1.98.1, then ran the distributed Engine against Trino 483 on Delta v1 (504,000,000 rows; 126 files; 6,003,049,757 active bytes; manifest SHA-256 `bf03a15cb76b359738f69012a010a3a434a3fd2ecfb1eba66036e3083d7bde92`). Both engines used the same temporary Docker volume and equal 4 CPU / 8 GiB budgets. One query (`sum_by_surface`) was effectively tied on warm median: Kaveon 1.483 s, Trino 1.456 s. In the separate concurrency-4 mix (`sum_by_surface`, `sum_by_country`, `sum_by_pair`, `one_day`), all 12 requests per engine matched exact rows and schemas with zero failures. Kaveon's median per-round response-throughput ratio was 1.555× Trino's; its median p95 latency ratio was 0.643×. The pooled exact-result QPS was 0.480 vs 0.302 (1.59×), and pooled p95 was 8.41 s vs 13.71 s. This is a positive result for this one local mixed workload, not a general Trino win. Host page-cache state was shared and uncontrolled. Full provenance and metric definitions are in the [current-source 504M receipt](evidence/engine-504m-current-source-trino-483-2027-01-01.json); the 120 KB raw report remains local-only under ignored `tmp/`.
- **Current-source Trino client contract — January 1, 2027 local.** The stock Trino Python DB-API client 0.339.0 ran all 101 frozen result-contract cases against Trino 483 and the current-source Kaveon image; 101 passed, zero failed. The checks cover decoded result values, full column type signatures, and fixture-declared error fields. Kaveon ran as a single local coordinator, so this is client/result-wire evidence only. Its client-facing result origin was explicitly set to the loopback Docker port; the first attempt without that setting failed because the client followed an internal `localhost:8080` result URL. The successful rerun used explicit insecure-development mode with the port published only to loopback. Image/build provenance and fixture hash are in the [client-contract receipt](evidence/trino-client-contract-current-source-2027-01-01.json); the sanitized raw report stays local-only under ignored `tmp/`.

- **Workspace gate — 2026-12-31 local.** `cargo test --manifest-path engine/Cargo.toml --workspace --all-targets -j 1` completed with exit code 0. The Engine workspace unit-test suites and their all-target benchmark harnesses passed; the server's cross-encoding and local/distributed differential sweep took 560.31 seconds. This is local test evidence, not a live cloud qualification or a Trino performance comparison.

- **SQL correctness.** The Windows debug replay against local Trino 483 covered all 137 populated deterministic fixture files: 5,245 cases over three rounds (15,735 comparisons; fixture manifest SHA-256 `161fca5248fe4dfe673392e94fe1837956d885a9e314a2abaad61b97ef43b67b`). It matched 15,675/15,735. Twenty distinct fixture cases differed on each round: 19 malformed-input cases where Trino returns `GENERIC_INTERNAL_ERROR` while Kaveon returns a value or a specific `INVALID_FUNCTION_ARGUMENT` error, plus geography precision batch `987654/6`, row 30, with two one-ULP values. A separate current-source Linux release replay used the same corpus and matched 15,667/15,735. Its 22 repeatable mismatching cases per round were those 19 malformed-input cases, the geography case, and two beta-distribution precision cases (one to four ULPs); the 66 stable mismatches are those cases repeated across three rounds. Two additional HTTP 404 responses occurred in round two only. An eight-client, ten-round focused follow-up reproduced the two beta differences in every round and matched both planar/weighted cases in all rounds; it did not reproduce either 404. A temporary `libm::log` experiment preserved Windows regression tests but did not close the Linux beta differences and introduced additional value differences, so it was reverted. Linux image and binary digests and counts are in the [full SQL differential receipt](evidence/engine-sql-trino-483-2027-01-01.json); raw reports remain local-only under `tmp/`. The corpus reconfirmed 701 signature examples and 22 invariant contracts, with zero signature probe failures; all 20 random-function contracts passed 256 samples each. Eighty-five signatures remain unprobed. Malformed-input cases count as parity divergences even where Trino's reference returns an internal error. This is not 100% exact SQL parity.
- **Expanded pre-HMAC release replay — 2027-01-01 local.** Rebuilt `kaveon-server` from the current `dev` checkout and ran all 138 populated fixtures against Trino 483 with eight clients for three rounds (5,251 cases per round; fixture manifest SHA-256 `23c88b1cc8ce3a6e2b628959c9a448a4e214dbdf78e5faa807eee66f1c64a831`). The raw exact comparison recorded 15,675 exact results out of 15,753 cases: 78 exact differences, comprising 19 malformed-input error differences, one geography precision case, and six integer bit-function overloads that Trino rejects with `FUNCTION_NOT_FOUND` while Kaveon evaluates. Marked those six as declared Kaveon extensions, then reran the same 3-round corpus. The categorized run reports 15,675 exact, 18 extension comparisons, and 60 unexpected mismatches. The extension classification checks Trino's exact function-not-found error and Kaveon's declared result type and value on every round; it does not count those cases as exact parity. The comparison and regression unit suite passed 45/45. The same binary passed 2,577/2,577 comparisons in the three-round signature-focused run; the reference signature census remains 701 exact examples, 22 invariant contracts, zero failed probes, and 85 unprobed signatures. Binary hash, fixture manifests, counts, and classes are recorded in the [differential receipt](evidence/engine-sql-trino-483-2027-01-01.json); detailed query results stay local-only in ignored `tmp/`. This expanded release run supersedes the earlier Windows-debug count for the newer fixture set, but does not close the remaining parity gates.
- **HMAC empty-key extension and post-fix full replay — 2027-01-01 local.** Empty HMAC keys now produce the RFC-compatible MD5/SHA-1/SHA-256/SHA-512 values, verified against independent standard-library vectors. Trino 483 returns the same `GENERIC_INTERNAL_ERROR` on each empty-key probe, so the four behaviors are recorded as Kaveon extensions, not exact parity. The harness now checks repeated reference-error identity independently of its exact-parity gate, allowing a declared extension only when the reference error, Kaveon type, and expected result all match. On the rebuilt release binary, all 138 populated fixtures ran against Trino 483 with eight clients for three rounds: 15,675 exact comparisons, 30 declared extensions (six integer bit overloads plus four empty-key HMAC functions across three rounds), and 48 unexpected mismatches (16 distinct cases per round). Signature coverage was 701 exact examples, 22 invariant contracts, zero failed probes, and 85 unprobed signatures; all 20 random-function contracts passed 256 samples each. The comparison/test harness unit suite passed 41/41. Full counts and hashes are in the [post-HMAC receipt](evidence/engine-sql-trino-483-2027-01-01.json); the 33 MB per-case report is local-only under ignored `tmp/`. This remains short of exact parity.
- **SQL behavior extension follow-ups — 2027-01-01 local.** Four valid fixed-width `reverse(CHAR)` cases returned correctly typed, space-padded reversed values from Kaveon while Trino 483 returned a stable `GENERIC_INTERNAL_ERROR`; a focused three-round replay produced 12 declared extensions with zero unexpected mismatches. A separate three-round replay confirmed Kaveon returns typed JSON `NULL` for a negative `json_array_get` index where Trino 483 returns the same internal error, adding three declared extensions. Reclassifying those five cases in the stored post-HMAC full replay gives 15,675 exact comparisons, 45 extension comparisons, and 33 unresolved mismatches (11 cases per round: 10 malformed-input error differences and geography precision). This is an offline reclassification of the stored full-run results plus two focused live replays, not a new full-corpus run. The local image source commit is unverified; details are in the [SQL differential receipt](evidence/engine-sql-trino-483-2027-01-01.json).
- **Geography precision follow-up.** The one batch mismatch remains an exact Trino-result divergence. A 140-digit Decimal calculation of row 30's exact binary64 inputs, using both cross/dot/`atan2` and haversine/`atan2`, agrees on `12479.0301972333218202177378806…` km. Kaveon's `12479.030197233322` is the nearest binary64 value; Trino 483 returns `12479.030197233324`, about 321 times farther from the high-precision result. This is a mathematically more accurate Kaveon answer, but it is still not exact Trino compatibility. Prior native Rust trig, portable `libm`, and haversine screening did not yield a compatible formula across the 12 precision batches; no source change was retained. Full details and errors are in the [SQL differential receipt](evidence/engine-sql-trino-483-2027-01-01.json) and Trino 483 [`GeoFunctions.java`](https://github.com/trinodb/trino/blob/483/plugin/trino-geospatial/src/main/java/io/trino/plugin/geospatial/GeoFunctions.java).
- **Function signatures.** The signature-focused corpus passed 2,577/2,577 comparisons over three rounds. It verified 701 signatures with exact examples and 22 invariant contracts (two clock functions, 18 `rand`/`random` overloads, `uuid()` and `objectid()`); zero probed signatures failed. Eighty-five Trino 483 signatures remain unprobed: 35 sketch/statistical signatures, 31 geometry signatures, 15 machine-learning signatures, three higher-order/table signatures, and `variant_is_null`. The nine implemented BingTile scalar signatures now have checked-in differential probes and passed all rounds. `geometry_to_bing_tiles(geometry, integer)` remains unimplemented and is not counted as supported. Random and identifier contracts used 256 samples per signature; clock type, stability, and date-agreement checks passed. A finite signature census does not mean all SQL syntax or query behaviors are covered.
- **T-SQL.** The 201-case read corpus includes 196 planner cases and five expected rejections. Verify results and errors against a live SQL Server before making a broader claim. Federation, client type coverage and transaction recovery still require separate execution tests.
- **Delta.** Snapshot 1 is the second table commit. The personal storage inventory recorded 17 Delta tables and 142 active files with none missing. Recheck current manifests on the target installation. Reader protocol 3 support is limited to the [documented subset](../engine/storage-and-catalogs.md#delta-table-versions).
- **Fresh matched 504M rerun — January 1, 2027 local.** The current-dev image was compared with Trino 483 on Delta v1 snapshot 1 (504,000,000 rows, 126 active files, 6,003,049,757 active bytes; file-manifest SHA-256 `bf03a15cb76b359738f69012a010a3a434a3fd2ecfb1eba66036e3083d7bde92`). Both engines used the same temporary Docker named volume and equal 8 CPU / 16 GiB budgets. Kaveon used one coordinator and four workers with cgroup-detected local parallelism and four Delta readers; Trino used one node. Engine result caching was disabled; each query had one warmup and three measured samples. All five queries returned exact rows and schemas in every sample. Kaveon won all five warm medians:

| Query shape | Rows returned | Kaveon median | Trino 483 median | Kaveon / Trino latency |
|---|---:|---:|---:|---:|
| `sum_by_surface` | 6 | 0.904 s | 1.062 s | 0.85× |
| `sum_by_country` | 50 | 0.968 s | 1.405 s | 0.69× |
| `sum_by_pair` | 50 | 2.923 s | 5.985 s | 0.49× |
| `one_day` | 1 | 0.112 s | 0.207 s | 0.54× |
| `count_distinct_user_id` | 1 | 1.008 s | 8.445 s | 0.12× |

These are warm, serial, local Docker results for this snapshot, topology, and five-query set. A later four-client same-query screen is recorded below; it does not qualify broad concurrent throughput. Guest page-cache eviction was not measured in this rerun. The default four-worker 4 CPU / 8 GiB named-volume profile lost `sum_by_surface` (1.606 s vs 1.439 s, 1.12×). A separate Windows bind-mount run was slower (4.610 s vs 2.257 s, 2.04×); raising its Delta reader cap from two to four regressed further to 2.35×. A tuned two-worker profile at 4 CPU / 8 GiB (0.25 CPU coordinator, local parallelism two, two Delta readers) returned exact results and won all five warm medians in that run: 0.98× surface, 0.88× country, 0.57× grouped pair, 0.37× one-day, and 0.10× exact distinct latency. This profile is not a deployment default recommendation. The repeated surface query and four-client screen below show that the five serial wins are run-specific; cold-cache and cloud storage remain unqualified. Both compute profile and storage path affect the outcome. The current receipt, image digests, run IDs, exact result hashes, and sample values are in [the January 1 504M receipt](evidence/engine-504m-local-receipts-2027-01-01.json); full raw reports remain ignored under local `tmp/`. These results do not establish broad Trino superiority or production reliability. The previous December 9 measurements remain available in [the historical 504M receipt](evidence/engine-504m-local-receipts-2026-12-09.json).
### Four-client 504M concurrency screen — January 1, 2027 local

Repeated the tuned two-worker 4 CPU / 8 GiB profile on the same Delta v1 snapshot and `sum_by_surface` query, then ran four simultaneous clients for three rounds per engine. Trino 483 and Kaveon used equal 4 CPU / 8 GiB budgets and the same staged files. All 12 requests per engine returned the exact six-row result and schema; there were zero failures or mismatches.

| Measure | Kaveon | Trino 483 | Kaveon / Trino |
|---|---:|---:|---:|
| Serial warm median | 1.503 s | 1.423 s | 1.056× latency |
| Four-client pooled exact throughput | 0.678 QPS | 0.703 QPS | 0.963× throughput |
| Four-client pooled p95 | 5.926 s | 5.884 s | 1.039× latency |

The serial sample and concurrency screen do not reproduce the earlier five-query serial profile’s `sum_by_surface` win. This profile is therefore variable and slightly behind Trino on this repeated query and concurrent batch; do not present the earlier result as a stable surface-query win. The test covers only same-query concurrency at four clients on this local profile. Host page-cache state was shared and uncontrolled, and the concurrency batch is only three rounds. Receipt: [mixed-load JSON](evidence/engine-504m-local-mixed-load-2027-01-01.json). This is not broad concurrency, cold-cache, cloud, reliability, or engine-wide qualification.

### Four-query mixed 504M screen — January 1, 2027 local

A four-client batch rotated `sum_by_surface`, `sum_by_country`, `sum_by_pair`, and `one_day` over the same Delta v1 snapshot. Both engines had equal 4 CPU / 8 GiB budgets; Kaveon used two workers and the tuned two-reader profile. Across three batches, all 12 requests per engine matched exact results and schemas with zero failures.

| Measure | Kaveon | Trino 483 | Kaveon / Trino |
|---|---:|---:|---:|
| Four-query pooled exact throughput | 0.478 QPS | 0.311 QPS | 1.575× throughput |
| Four-query pooled p95 | 8.514 s | 13.194 s | 0.635× latency |

This screen used the previously identified Kaveon image digest `sha256:76fab27e138c534750da3847d7549618d2f7a08d110fa2d0a62e8d39817b9d81`, not a fresh build of the latest source. The attempted current-source Docker build failed fetching crates.io dependencies after TLS handshake errors. The exact image/runtime provenance caveat and each batch are in the [mixed-shape receipt](evidence/engine-504m-local-mixed-shapes-2027-01-01.json). Host cache state was shared and uncontrolled. Treat this as a positive four-query, four-client result on that image/profile only, not current-source, cold-cache, cloud, or engine-wide proof.

### Earlier merged-build distributed comparison — December 31, 2026 UTC (superseded above)

Ran the exact `sum_by_surface` query through Kaveon's distributed coordinator and two workers, against Trino 483, on the same 504,000,000-row Delta v1 snapshot (126 active Parquet files). Both read the same temporary Docker named volume and file set. Kaveon and Trino had equal aggregate limits of 4 CPU / 8 GiB; Kaveon's coordinator used 1 CPU / 2 GiB and each worker 1.5 CPU / 3 GiB. Kaveon image was built from merged commit `cbc0cf91dbd553aa1fe266b9c66e34173a0676a6`; Trino image digest was `sha256:db58cc93e593a2706553745f276bb119c9810e69918be56ecde088ba7ccb0534`.

| Run | Kaveon warm median | Trino 483 warm median | Correctness | Result |
|---|---:|---:|---|---|
| Default distributed scan | 2.024 s | 1.469 s | Exact rows and schema in all samples | Kaveon 1.38× slower |
| 4 scan partitions per worker, 4 local readers | 1.800 s | 1.519 s | Exact rows and schema in all samples | Kaveon 1.18× slower |
| Same plus projected read-ahead | 1.772 s | 1.458 s | Exact rows and schema in all samples | Kaveon 1.21× slower |
| Same plus projected read-ahead, guest page cache evicted before each timed sample | 1.768 s warm; 2.059 s guest-cache-evicted | 1.409 s warm; 1.533 s guest-cache-evicted | Exact rows and schema in all samples | Kaveon 1.25× slower warm; 1.34× slower after guest eviction |
| Four workers, 8 CPU / 16 GiB, 4 partitions per worker, 4 readers | 1.531 s | 1.097 s | Exact rows and schema in all samples | Kaveon 1.40× slower |
| Four workers, same budget, two aggregate threads and UTF-8 view | 1.309 s | 1.064 s | Exact rows and schema in all samples | Best screened serial setting; Kaveon 1.23× slower |
| Four workers, same budget, eight partitions per worker | 4.205 s | 1.098 s | Exact rows and schema in all samples | Kaveon 3.83× slower |
| Four concurrent clients, mixed query shapes, two workers / 4 CPU / 8 GiB | 0.333 exact QPS | 0.247 exact QPS | 12/12 exact requests per engine; no failures | Kaveon 1.27× pooled exact QPS; pooled p95 14.37 s vs 21.31 s |
| Four concurrent clients, mixed query shapes, four workers / 8 CPU / 16 GiB, two aggregate threads and UTF-8 view | 0.274 exact QPS | 0.369 exact QPS | 12/12 exact requests per engine; no failures | Kaveon 0.66× pooled exact QPS; pooled p95 16.99 s vs 13.70 s |
| Same four-worker mix with 20% per-task memory reservation | 0.325 exact QPS | 0.377 exact QPS | 12/12 exact requests per engine; no failures | Kaveon 0.86× pooled exact QPS; pooled p95 14.69 s vs 13.54 s |
| Same four-worker mix with runtime-detected local parallelism and an 8 KiB Parquet buffer | 0.329 exact QPS | 0.374 exact QPS | 12/12 exact requests per engine; no failures | Kaveon 0.79× pooled exact QPS; pooled p95 14.57 s vs 13.77 s; serial median 1.448 s vs 1.198 s |

Each mixed-load result is one run of three batches, four clients per batch, after serial warmups. Query order was rotated and engine order alternated. The outcome changes with scale: Kaveon leads this mix at two workers but trails at four. At four workers, lowering the task-memory reservation from 65% to 20% raised Kaveon's pooled exact throughput from 0.274 to 0.325 QPS and measured cluster CPU use from about 4.2 to 6.2 cores; Kaveon remained behind Trino's 0.377 QPS. Runtime-detected local parallelism measured 0.329 QPS versus Trino's 0.374 QPS in a repeat, with 12/12 exact requests per engine and no failures. Changing the Parquet buffer from 32 KiB to 8 KiB did not help: serial median was 1.448 s versus Trino's 1.198 s, and mixed throughput was 0.329 versus 0.374 QPS with p95 14.57 versus 13.77 seconds. This run's Kaveon scan read 791 MB compressed for 492 MB selected, retaining the read-amplification gap. Raising aggregate threads from two to four at the 20% reservation reduced Kaveon to 0.292 QPS. This is evidence that admission pressure accounts for part, but not all, of the concurrency gap. On the four-worker serial screen, 8 KiB and 16 KiB Parquet buffers, a 64K row batch, lower task-memory reservation, and partial round-robin dispatch did not beat the two-thread/UTF-8-view setting; eight partitions per worker regressed sharply. Guest eviction used per-file `POSIX_FADV_DONTNEED` and verified residency in the isolated Docker volume; Docker Desktop host, filesystem, and device caches remained outside the check. This is guest-cache-evicted evidence, not a guaranteed device-cold run. Spill, worker-loss, federation, and end-to-end client latency are not covered. Memory mapping regressed the two-worker serial median to 1.858 s. Raw receipts remain in ignored local `engine/audit/` and are not part of the repository.

#### Matched Delta reader-lane candidate check — December 31, 2026

To check whether assigned Delta scans were missing configured read-ahead, compared the current Kaveon image with a local candidate containing only a worker reader-lane change. Each run used the same 504M-row Delta v1 snapshot, pinned Trino 483 digest `sha256:db58cc93e593a2706553745f276bb119c9810e69918be56ecde088ba7ccb0534`, four Kaveon workers, a matched 8 CPU / 16 GiB engine budget, one warmup, three timed samples, and the same grouped `sum_by_surface` query. All samples returned the exact six-row result/schema, with 33 distributed tasks, four active workers, and balanced exchange.

| Image | Kaveon samples (ms) | Kaveon median | Trino samples (ms) | Trino median |
|---|---:|---:|---:|---:|
| Current control `sha256:e4344a698ee2dc236350bb76ea39b9337778f5a390f9a1ba359dc592cc6943be` | 1524.13, 1573.77, 1462.76 | 1524.13 | 1223.24, 1098.44, 1223.33 | 1223.24 |
| Candidate `sha256:3ecf85cdae8c65142f0ab2dbd264ffc5227e97a924bc8b9e7169186555405336` | 1580.38, 1574.25, 1556.52 | 1574.25 | 1180.52, 1184.73, 1119.88 | 1180.52 |

The candidate was 3.3% slower than control by Kaveon median. Both images already reported local Delta read-ahead and up to four overlapping reader calls; the patch did not increase concurrency for this query. No source change was retained. Kaveon was slower than Trino in both runs; these three-sample results are scoped to this query and snapshot, not an engine-wide claim. Raw reports are local and ignored: `engine/audit/scan-delta-lanes-control-20261231/report.json` and `engine/audit/scan-delta-lanes-candidate-20261231/report.json`.

The compatibility gate remains open. Signature evidence covers 701 exact probes and 22 invariant-contract signatures out of 808; 85 signatures remain unprobed. The stored post-HMAC three-round full replay has 15,675 exact comparisons, 45 declared extensions, and 33 unresolved mismatches after four fixed-width `reverse(CHAR)` cases and one JSON negative-array-index case were classified and focused-replayed. Those 33 are 10 malformed-input error cases and one geography precision case per round. This count is a reclassification of the stored replay, not a newly rerun full corpus; see the SQL differential receipt for source/image provenance. Live SQL Server/T-SQL differential results and broader reliability qualification remain outstanding. Do not call SQL coverage complete or claim overall Trino superiority.

### 504M single-node follow-up — 2026-12-31

This is a separate warm-cache, single-node comparison on the same 6,428,640,299-byte Parquet file (504,000,000 rows). Kaveon was built from source commit `14454b25ffcc6ff282179c640093e4bbf0b7ad05`; Trino was pinned to 483, image digest `sha256:db58cc93e593a2706553745f276bb119c9810e69918be56ecde088ba7ccb0534`. Both were limited to 4 CPUs and 8 GiB. Kaveon's temporary coordinator ran on the host with affinity to four logical CPUs and an 8 GiB process cap; Trino ran in the pinned container. Both clients fetched the complete result. Kaveon sent `result_cache=false` and `use_statistics=false` on every statement. The engines ran in alternating order after two or three warmups per query, with five timed rounds. Host and Docker cache layers were not controlled and may differ; cold-cache behavior was not measured.

| Query shape | Kaveon median | Trino 483 median | Exact result/schema |
|---|---:|---:|---|
| Full scan `SUM(actions)` | 0.703 s | 0.913 s | Match in 5/5 rounds; result `6078000539` |
| Full scan grouped by `region`, `COUNT(*)`, `SUM(actions)` | 28.879 s | 8.700 s | Match in 5/5 rounds; six groups |
| Same grouped query, Kaveon configured for four local Parquet readers against a direct file table | 17.309 s | 8.634 s | Match in 5/5 rounds; six groups |

The five measured wall-time samples (seconds) were: scalar sum, Kaveon `[0.594, 0.728, 0.598, 0.703, 0.728]`, Trino `[0.913, 0.995, 0.954, 0.817, 0.845]`; directory group, Kaveon `[27.818, 28.788, 29.778, 28.879, 30.128]`, Trino `[8.732, 8.614, 8.702, 8.700, 8.580]`; direct-file group with four readers, Kaveon `[16.411, 17.369, 17.309, 18.696, 15.770]`, Trino `[8.588, 8.518, 8.865, 8.895, 8.634]`.

The four-reader Kaveon case used the same physical file as the directory-table case and the Trino table. It is a tuned local-file path, not a different dataset. Kaveon telemetry for this path showed four concurrent reader calls, 654–656 MB of compressed columns read, about 13 seconds in Parquet iteration, and about 17 seconds end-to-end. The default directory-table path did not activate local row-group lanes. This is a concrete string-key scan/aggregation performance gap to investigate; the scalar aggregate result does not offset it. A first four-reader run without CPU affinity was discarded; the reported four-reader samples were collected after pinning Kaveon to the same four-CPU allowance as Trino.

### Shape-aware local Parquet reader follow-up — 2026-12-31

The server now dispatches a local directory table containing exactly one top-level Parquet file through the existing memory-bounded row-group reader. With no `KAVEON_LOCAL_PARQUET_SCAN_READERS` override, a single fixed-width projection stays serial; projections with multiple columns or variable-width text use process parallelism capped at four and at the query's `local_parallelism` only when the query-memory ceiling is at least 128 MiB. Smaller budgets stay serial. Directories with multiple files, nested directories, and remote objects keep their previous scan path. The focused planner tests cover the one-file directory resolution, projection heuristic, and low-memory guard.

The code was rebuilt from the working tree based on `82e1e432bf498652ad317203d96658197044ac9e`, with the same local 4-CPU/8-GiB Kaveon process and pinned Trino 483 container described above. Kaveon and Trino fetched complete results for five alternating timed rounds after two alternating warmups. Kaveon's result cache and statistics were disabled. The grouped query used the same 6,428,640,299-byte Parquet file: Kaveon registered its containing directory, and Trino read that directory through the same read-only bind mount.

| Query shape | Kaveon median | Trino 483 median | Exact result/schema |
|---|---:|---:|---|
| Full scan `SUM(actions)`; narrow fixed-width projection | 0.692 s | 0.770 s | Match in 5/5 rounds; result `6078000539`; both `bigint` |
| Full scan grouped by `region`, `COUNT(*)`, `SUM(actions)`; Kaveon one-file directory table | 16.489 s | 9.491 s | Match in 5/5 rounds; six groups; schemas match |

Timed grouped samples (seconds): Kaveon `[21.964, 16.361, 16.434, 16.489, 16.940]`; Trino `[8.829, 9.205, 9.491, 9.523, 9.556]`. Kaveon telemetry confirmed four concurrent reader lanes, all 504,000,000 rows read, and about 12.5 seconds in Parquet iteration for a representative sample. The directory dispatch worked and preserved the narrow-sum result, but the grouped string-key workload remains about 1.74× slower than Trino by median. This heuristic is a measured improvement path for the one-file-directory shape, not broad workload qualification. Cache layers were not controlled, and cold reads, concurrent load, spills, failure recovery, multi-file directories, and cloud storage were not tested.

Scope is deliberately narrow: two query shapes on one local fixture, one node per engine, warm shared caches, no concurrent workload, and no failure or spill test. This does not replace the distributed, cold-read, mixed-load, federation, or recovery qualification above and does not establish a general performance win. The SQL comparison numbers in this dated section are historical; the current parity result and open differences are recorded at the top of this handoff.

### 504M grouped-scan profile and tuning check — 2026-12-31

Replayed the grouped `region, COUNT(*), SUM(actions)` query against the same 6,428,640,299-byte file with the Kaveon coordinator and Trino 483 each limited to four CPUs and 8 GiB. Both clients fetched the complete six-row result and matched the full schema exactly in every run. The current Kaveon text-key count/sum specialization measured a 16.970 s median over five timed rounds (samples 16.413, 18.164, 18.274, 16.683, 16.970 s); Trino measured 9.408 s (9.006, 9.404, 9.408, 9.474, 9.526 s). A three-round run with that specialization disabled measured Kaveon at 17.816 s median (15.937, 17.816, 17.995 s) and Trino at 9.396 s (9.368, 9.471, 9.396 s). The overlap and short baseline sample do not establish a repeatable end-to-end gain from the specialization.

The Kaveon scan record for this query shows all 504,000,000 rows selected across 168 row groups and 655,520,876 compressed bytes read for the two projected columns. It reports four concurrent reader calls and 12.42–12.92 s in Parquet batch iteration; local file-read time was about 0.26 s. This puts the dominant measured interval in Parquet iteration/decode rather than request planning, result serialization, or physical file-read waiting.

Two reader-size checks did not improve this workload. With the same build and 4-CPU limit, a 32,768-row default measured 16.793 s median over three rounds versus Trino's 9.383 s; a 131,072-row default measured 22.006 s versus 9.378 s. A two-reader override measured 17.958 s versus 9.432 s. These are short local warm-cache probes, not general batch-size qualification. Keep the existing 65,536-row default and four-reader auto selection. Treat the grouped query as an open scan/decode performance gap; do not claim that the aggregate specialization or these settings close it.

One additional CPU-time diagnostic used the same six-row query, fixture, and 4-CPU/8-GiB limits, with full client fetch. Kaveon used 34.56 process CPU seconds over 17.95 wall seconds (about 1.93 average cores). Trino used 34.32 container CPU seconds over 8.74 wall seconds (about 3.93 average cores). The rows matched exactly. This is one diagnostic sample, not a repeated CPU benchmark; it indicates that total CPU work was similar while Trino used the available cores more fully. Together with the four observed Kaveon reader calls, this points the next investigation toward Kaveon's scan/aggregate scheduling and pipeline overlap. It does not establish a cause or an optimization yet. The Kaveon process was stopped after the diagnostic.

### Round-robin partial dispatch screening — 2026-12-31

The per-thread profile showed the Kaveon query caller accounting for about 15.9 CPU seconds. `ParallelPartials` was hashing and taking each input batch on that caller before the grouped aggregate workers could consume it. Expanded the existing opt-in `KAVEON_PARTIAL_ROUND_ROBIN=1` path to allow one-key, non-distinct integer `COUNT`/`SUM`; partial states are merged by the final aggregate, so the worker inputs need not have disjoint keys. Floating-point sums and order-sensitive aggregates retain the existing dispatch path. No default changed. The comparison used the same newly built Kaveon binary and the same physical Parquet file (Trino's fixture file was a hard link to Kaveon's source), full six-row fetch, 4-CPU/8-GiB limits, and two warmups per engine. Candidate and control were separate three-round blocks because the setting is process-scoped; all results and schemas matched Trino each time.

| Setting | Kaveon samples | Kaveon median | Trino samples | Trino median |
|---|---|---:|---|---:|
| `KAVEON_PARTIAL_ROUND_ROBIN=1` | 14.668, 14.388, 14.701 s | 14.668 s | 9.504, 9.457, 9.527 s | 9.504 s |
| Unset (control) | 16.680, 15.958, 15.944 s | 15.958 s | 8.768, 9.144, 9.455 s | 9.144 s |

The candidate reduced Kaveon's median wall time by about 8% relative to this short control block, while remaining about 1.54× slower than Trino in its own block. Process CPU samples were 26.56, 26.08, and 27.34 s for the candidate and 39.89, 40.19, and 40.38 s for the control. This supports keeping the setting as an opt-in screening control; it is not enough evidence to enable it by default or call the scan competitive. The setting may increase duplicate partial groups for high-cardinality keys, so broader cardinality, float exactness, spill, and mixed-load qualification is still required.

### Replay on a new machine

Follow the [SQL harness setup](../../benchmarks/sql/README.md) to start the local servers. From the repository root, supply the two local endpoints and the path to the exact server binary in the environment variables below. The known-gaps file is metadata and the T-SQL bit tests use a separate dialect.

```powershell
$fixtures = Get-ChildItem benchmarks/sql/fixtures/*.json |
    Where-Object Name -NotIn 'bit-fields-tsql.json','trino-sql-known-gaps.json' |
    Sort-Object Name | ForEach-Object { '--fixture', $_.FullName }
python benchmarks/sql/compare.py --kaveon $env:KAVEON_URL --trino $env:TRINO_URL --kaveon-binary $env:KAVEON_BINARY --clients 8 --rounds 3 --signature-coverage @fixtures --output engine/audit/replay.json
python scripts/validate-tsql-compatibility-tracker.py
python benchmarks/sql/export_examples.py --check
node scripts/validate-docs.mjs
```

Compare failures by query and response, including types, NULLs and error codes. A nonzero replay exit requires inspection. See [distributed qualification](../../engine/qualification/README.md) for the separate 504M setup.

## Earlier isolated candidate (historical)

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

## Earlier candidate work (historical)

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
- The worktree is clean after pushing the snapshot. No merge to `dev` has happened yet.\n
