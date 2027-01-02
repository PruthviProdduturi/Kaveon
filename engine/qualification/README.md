# Engine qualification environment

This suite checks small deterministic SQL fixtures against DuckDB and Trino 483.
Kaveon reads generated Parquet files; DuckDB reads the same Arrow values; Trino
reads equivalent explicitly typed BIGINT VALUES relations. It compares ordered row
values, including NULLs, and reports errors. It is not a throughput benchmark,
a complete type-compatibility suite, or a same-lake-files Trino comparison.

## Setup on Windows

Use Python 3.11 and the native Rust prerequisites in the
[development environment guide](../../docs/engineering/development-environment.md).
From the repository root:

```powershell
. ./scripts/dev-env.ps1
py -3.11 -m venv engine/qualification/venv
& engine/qualification/venv/Scripts/python.exe -m pip install -r engine/qualification/requirements.txt
docker compose -f engine/qualification/compose.yml up -d --wait
cargo build --locked --release --manifest-path engine/Cargo.toml --bin kaveon-server --bin kaveon
```

The Compose project isolates its services and binds only loopback:

| Service | Address | Purpose |
|---|---|---|
| Trino 483 | `http://127.0.0.1:18080` | SQL reference, bundled CLI and TPCH generator |
| PostgreSQL 17 | `127.0.0.1:15432` | Independent relational reference and integration fixtures |

Both container images are pinned by digest. PostgreSQL's checked-in credentials
are disposable local fixture values, not production credentials. Its data lives
in this Compose project's named volume. No cloud resources are provisioned.

## Run the gates

```powershell
# Coordinator-local baseline plus known semantic regressions.
& engine/qualification/venv/Scripts/python.exe engine/qualification/smoke.py --server-bin engine/target/release/kaveon-server.exe --regressions --output tmp/qualification-local-release

# Real coordinator plus two workers; local fallback fails the gate.
& engine/qualification/venv/Scripts/python.exe engine/qualification/smoke.py --server-bin engine/target/release/kaveon-server.exe --workers 2 --output tmp/qualification-distributed-release
```

Each invocation starts its own temporary Engine processes, waits for readiness
and worker discovery, uses a fresh internal exchange token, and stops only the
processes it created. Logs and `report.json` remain in the output directory.
Reports include the Git revision, committed Engine tree ID, dirty-tree paths,
binary SHA-256, fixture checksums, reference versions, SQL, expected/actual rows,
and distributed stage counts. The tree ID identifies committed source; the
binary hash identifies the actual executable and does not prove its provenance.

A nonzero exit status means failure. Known regressions are not marked xfail or
silently omitted. The last recorded run of this coordinator smoke suite passed
37 SQL cases; it also checks authenticated paging and replay. The separate Trino
differential corpus is broader and its current local image evidence is recorded
below. See the
[readiness evidence and open gates](../../docs/engineering/engine-readiness-qualification.md).

## Trino client result contract

With a running, ready Kaveon coordinator and Trino 483, compare the 106
read-only statements in [the client corpus](fixtures/trino-client-contract.json).
They use inline values. Kaveon needs an accessible default catalog and schema.
For a local Kaveon coordinator on port 8081 and the reference Compose service,
run this command with the qualification Python environment active.

```powershell
python engine/qualification/trino_client_contract.py --kaveon http://127.0.0.1:8081 --trino http://127.0.0.1:18080
```

The loopback command is local API/client testing only. For this qualification
goal, runtime comparisons must run in Work AKS; local Docker or host runs can
validate code and harness behavior but are not runtime evidence. Use the
[distributed AKS evidence workflow](#distributed-execution-evidence) for the
runtime comparison.

For a host process, add `--kaveon-binary <path-to-the-serving-kaveon-server>` so
the report records the executable SHA-256. The runner also records the fixture
digest, the Engine health/readiness response, harness revision and dirty-worktree
state. If the endpoint is served from a container, record that image's immutable
digest with `--kaveon-image-id sha256:<64 lowercase hex digits>`; the runner
validates and stores it in the report. A mutable tag is not sufficient build
identity.

Trino 483 is the default reference. To qualify a newer local image without
changing that baseline, pass `--expected-reference-version 484`; the runner
checks `/v1/info` and refuses a different version before executing any cases.

For a token-protected Kaveon endpoint, set `KAVEON_TRINO_CLIENT_TOKEN` before
running the command. The client sends it as a bearer token; authenticated Trino
connections require HTTPS. The local Compose coordinator advertises its
loopback origin by default, while the Engine Helm chart advertises its
certificate-covered coordinator Service DNS unless `trinoPublicOrigin` is
overridden.

The runner fetches every result page and compares ordered rows, column names,
type names and structured signatures. It preserves IEEE NaN equality for
comparison and emits stable JSON encodings for non-finite floats, binary
values, and maps with non-string keys in reports (as typed `map_entries`). For the missing-column case it checks the error name,
number and category. A mismatch produces a failing exit code. Pass
`--output <path>` to save both observations locally. This remains a focused
client contract corpus, not broad Trino SQL compatibility qualification.

## Trino SQL and function differential

The SQL corpus compares supported expressions, functions, joins, aggregates,
windows, JSON behavior, and stable error identities through the Trino protocol.
By default the runner includes both `trino-sql-parity.json` and
`trino-relational-parity.json`; explicit `--fixture` arguments replace that
default and can be repeated to select a deliberate fixture set. Both endpoints
must be loopback; the runner expects Trino 483 by default and uses read-only
inline-value queries. It checks exact decoded rows, ordered column names and
types, and structured signatures. Zoned timestamps compare as instants after
client decoding, so this does not qualify
preservation of the original offset in display formatting.

```powershell
python benchmarks/sql/compare.py `
  --kaveon http://127.0.0.1:8081 `
  --trino http://127.0.0.1:18080 `
  --kaveon-image-id sha256:<64-lowercase-hex-digits> `
  --output tmp/qualification-trino-sql-parity/report.json
```

The report records each fixture name, digest, and case count. Use the following command to replay
both suites and the aggregate and numeric probes with eight concurrent sessions.
Each round must match the first reference result. These checks cover correctness
under load. Use the matched resource harness for performance measurements.

```powershell
python benchmarks/sql/compare.py `
  --kaveon http://127.0.0.1:8081 `
  --trino http://127.0.0.1:18080 `
  --clients 8 --rounds 3 `
  --fixture benchmarks/sql/fixtures/numeric-signatures.json `
  --fixture benchmarks/sql/fixtures/numeric-edges.json `
  --fixture benchmarks/sql/fixtures/bitwise-aggregates.json `
  --fixture benchmarks/sql/fixtures/regression.json `
  --fixture benchmarks/sql/fixtures/keyed-extrema.json `
  --fixture benchmarks/sql/fixtures/histogram.json `
  --fixture benchmarks/sql/fixtures/url-edges.json `
  --fixture benchmarks/sql/fixtures/text-overloads.json `
  --fixture benchmarks/sql/fixtures/array-edges.json `
  --fixture benchmarks/sql/fixtures/arbitrary-edges.json `
  --fixture benchmarks/sql/fixtures/top-n-edges.json `
  --fixture benchmarks/sql/fixtures/map-aggregate-edges.json `
  --fixture benchmarks/sql/fixtures/interval-edges.json `
  --fixture benchmarks/sql/fixtures/number-edges.json `
  --fixture benchmarks/sql/fixtures/temporal-signatures.json `
  --fixture benchmarks/sql/fixtures/calendar-signatures.json `
  --fixture benchmarks/sql/fixtures/vector-signatures.json `
  --fixture benchmarks/sql/fixtures/sequence-signatures.json `
  --fixture benchmarks/sql/fixtures/bucket-signatures.json `
  --fixture benchmarks/sql/fixtures/distinct-signatures.json `
  --fixture benchmarks/sql/fixtures/percentile-signatures.json `
  --fixture benchmarks/sql/fixtures/weighted-signatures.json `
  --fixture benchmarks/sql/fixtures/substring-signatures.json `
  --fixture benchmarks/sql/fixtures/calendar-formats-signatures.json `
  --fixture benchmarks/sql/fixtures/temporal-extractors.json `
  --fixture benchmarks/sql/fixtures/calendar-arithmetic.json `
  --fixture benchmarks/sql/fixtures/vector-edges.json `
  --fixture benchmarks/sql/fixtures/sequence-edges.json `
  --fixture benchmarks/sql/fixtures/sequence-batches.json `
  --fixture benchmarks/sql/fixtures/bucket-edges.json `
  --fixture benchmarks/sql/fixtures/distinct-edges.json `
  --fixture benchmarks/sql/fixtures/percentile-edges.json `
  --fixture benchmarks/sql/fixtures/weighted-edges.json `
  --fixture benchmarks/sql/fixtures/substring-edges.json `
  --fixture benchmarks/sql/fixtures/calendar-edges.json `
  --fixture benchmarks/sql/fixtures/epoch-edges.json `
  --fixture benchmarks/sql/fixtures/iso-edges.json `
  --fixture benchmarks/sql/fixtures/distinct-cardinality.json `
  --fixture benchmarks/sql/fixtures/distinct-precision.json `
  --fixture benchmarks/sql/fixtures/json-edges.json `
  --fixture benchmarks/sql/fixtures/text-edges.json `
  --fixture benchmarks/sql/fixtures/padding-edges.json `
  --fixture benchmarks/sql/fixtures/statistical-edges.json `
  --fixture benchmarks/sql/fixtures/sql-equations.json `
  --fixture benchmarks/sql/fixtures/trino-sql-parity.json `
  --fixture benchmarks/sql/fixtures/trino-relational-parity.json `
  --kaveon-image-id sha256:<64-lowercase-hex-digits> `
  --output tmp/qualification-trino-sql-parity/full-sql-parity.json
```

Add `--signature-coverage` to include all checked-in `*-signatures.json` probes.
The expanded suite includes open compatibility cases, so it can fail even when the default suite passes.
The runner reads `SHOW FUNCTIONS` from the live reference and groups distinct
signatures by name, argument types, return type and kind. A passing example
requires the checked-in SQL and matching, successful results in every round.
A generic signature may have only one concrete example. The report distinguishes
failed probes from unprobed signatures. A mismatch fails the run. An unprobed
signature remains unknown, even when all submitted queries pass.

The JSON edge fixture includes `json_array_get('[null]', -1)`. The reference
server at version 483 returns `GENERIC_INTERNAL_ERROR` for this negative index.
Kaveon returns SQL `NULL` for a selected JSON null in either direction.
The comparison counts the difference as a failure.

Case names must be unique across the selected fixtures. Use the default set or
the repeated explicit form for release evidence; a single `--fixture` is a
deliberately narrower run and its report identifies that narrower scope.

Use `--expected-reference-version 484` to run the same corpus against a local
Trino 484 image while retaining 483 as the default compatibility baseline.

The harness writes raw results to the path supplied with `--output`; by
convention, local runs are kept under the ignored `tmp/` directory. These
reports bind results to fixtures, binaries or image digests, reference versions,
and run conditions so maintainers can reproduce and investigate a pass. They
are not automatically published as product evidence. A finite local corpus
pass does not establish full SQL compatibility, cloud qualification, or a
general performance advantage. Publish a concise, sanitized release summary
only after the tested artifact and scope are fixed; keep per-run reports and
machine-specific details in the local or release evidence store.

The known-gap fixture is empty for the current declared corpus; this means no
case in that bounded fixture is currently marked unsupported, not that all SQL
compatibility gaps are closed. Add an explicit case when a gap is discovered and
reconcile the inventory against each passing corpus revision.
This remains a focused differential, not full SQL/function compatibility. Keep
the fixture and report versioned with each run; add cases from identified gaps
rather than treating the count as coverage.

## TPC-H exact result differential

The TPC-H Tiny comparison exports one immutable Parquet fixture from Trino 483,
then points both engines at the same bytes. The result/schema gate compares all
22 canonical read queries; it is separate from the ClickBench and 504M
performance runners. Trino's parallel `SUM(DOUBLE)` can vary at the last bit
with task scheduling, so the compatibility runner pins the reference
`task_concurrency` to 1 by default. The report records that session property.
This makes the exact reference reproducible; it does not make a mismatch
acceptable or establish equivalence under Trino's default parallel setting.

```powershell
python benchmarks/tpch/run_local.py `
  --engine-image kaveon-engine:<qualified-tag> `
  --query Q3 --query Q9 `
  --reuse-fixture tmp/<fixture-run> `
  --work-dir tmp/tpch-exact-parity-run
```

Omit `--query` to run the complete Q1–Q22 corpus. The fixture reuse command
verifies the recorded Parquet hashes before launching disposable containers;
the new run's report and Engine log stay below ignored `tmp/`. Override
`--trino-task-concurrency` only when deliberately qualifying another reference
execution policy, and retain the policy with the report. Do not add a numeric
tolerance to the exact result gate to hide floating-point reduction-order
mismatches.

## Result-cache SLO

The coordinator cache has a separate fail-closed harness. It compares an
uncached result with a cold cached result and repeated warm hits, records p50,
p95, p99 and maximum wall latency, checks exact result hashes, verifies that
`result_cache=false` does not add a hit, checks cache counters and clear
behavior, and requires the Engine's hit-latency metrics. Run it against an
admin-authenticated coordinator:

```powershell
$env:KAVEON_TOKEN = "<admin token>"
python engine/qualification/cache_slo.py `
  --server https://engine.example `
  --sql "SELECT COUNT(*) AS n FROM OpenSource.public.kaveon_events_enriched" `
  --output tmp/cache-slo/report.json
```

The restart gate is intentionally explicit. After restarting the coordinator,
run one identical query with a fresh report and pass a JSON file containing
`{"restart_miss": true}` through `--restart-evidence`; the harness never
claims restart behavior from a process it did not control. A successful run
still qualifies only the declared query and topology, not a shared cache or
arbitrary SQL workload.

## CLI gates

```powershell
# The packaged client's batch contract against a fixture coordinator (also run by the Engine workflow).
python engine/qualification/cli_workflows.py --cli engine/target/release/kaveon.exe

# The interactive shell driven through a Windows ConPTY (pip install pywinpty pyte):
# suggestion, Ctrl-R, prefix history, a multi-line paste, Ctrl-A/K/U, Ctrl-C.
$env:KAVEON_TOKEN = "<admin token>"
python engine/qualification/cli_pty_windows.py --cli engine/target/release/kaveon.exe --server http://localhost:8081
```

`cli_pty_windows.py` needs a reachable coordinator (the local Compose stack)
and checks the text each step leaves on a 120×32 screen; `--show` prints every
screen. It is Windows-only and not part of CI.

## Same-file comparison

The disposable Trino `lake` catalog uses a file metastore for local qualification
only. It reads the exact Parquet files generated under `tmp/qualification-lake`,
mounted read-only in the reference container. Kaveon discovers the corresponding
Delta v1 fixture tables; DuckDB independently reads their Parquet files. Each run
uses a fresh schema and retains fixture checksums for inspection.

```powershell
& engine/qualification/venv/Scripts/python.exe engine/qualification/same_files.py --server-bin engine/target/release/kaveon-server.exe --rows 1000000 --repetitions 5 --workers 5 --output tmp/qualification-same-files
```

This command checks six query results and records timing diagnostics after a
warmup, alternating engine execution order. Native Kaveon and containerized Trino
have unequal resource limits: **these timings cannot support a speedup claim**.
The corrected million-row five-worker comparison passes all six queries; the
original exchange/retry and projection-order failures remain recorded in earlier
reports.

For a resource-matched single-node comparison, build the release image and run:

```powershell
docker build -t kaveon-engine:qualification -f engine/Dockerfile engine
& engine/qualification/venv/Scripts/python.exe -m benchmarks.sql.gates.trino_benchmark_preflight --docker-image kaveon-engine:qualification --output tmp/qualification-matched/preflight.json
& engine/qualification/venv/Scripts/python.exe engine/qualification/same_files.py --docker-image kaveon-engine:qualification --rows 1000000 --repetitions 5 --local-parallelism 4 --throughput-rounds 20 --concurrency 4 --output tmp/qualification-matched
```

Both engines receive 4 CPUs and 8 GiB. The harness checks Trino's configured
limits, records image IDs, validates every result against DuckDB and alternates
engine order. Throughput uses the fixed equal-weight six-query workload with
the same concurrency and no retry of rejected queries. Kaveon replayable results
are explicitly released after full consumption, with cleanup included in timing;
otherwise repeated runs would exhaust the bounded retained-result quota. The provisional target
is 1.9 times Trino's successful queries per second, with zero errors. This does
not establish superiority on other workloads or overall feature coverage.
Native executables are copied into the report directory before launch so builds
cannot change or lock the binary being qualified.

For local Parquet scans, query-history diagnostics include Parquet `next()` call
count/time and local file-read call count/time. These are cumulative call-time
sums and may overlap across reader threads; a derived residual is an approximate
decode/other-work indicator, not a wall-time phase or CPU measurement. Local
read calls are counted while any Parquet `next()` call for that scan is active,
so concurrent metadata reads may be included. Use these fields to choose a
profiling experiment, not as exclusive attribution of query latency.

The same harness supports a two-worker Docker topology for distributed
correctness qualification. It gives **each** Kaveon coordinator and worker 4
CPUs/8 GiB, while Trino remains one 4-CPU/8-GiB node, so aggregate Kaveon
resources are larger. These runs are not performance-comparable and cannot pass
the publication gate. The harness creates a disposable Docker network and uses
container DNS for coordinator discovery; non-metadata cases must report
distributed stages:

```powershell
& engine/qualification/venv/Scripts/python.exe engine/qualification/same_files.py --docker-image kaveon-engine:qualification --suite extended --rows 500000 --customers 50000 --warmups 1 --repetitions 2 --workers 2 --output tmp/qualification-docker-2worker
```

The two-worker run is a distributed correctness gate. Keep it separate from
the single-node performance publication gate because the topologies and
aggregate resource limits differ. The 2026-11-27 reports under
`tmp/qualification-work-aks/local-baseline-20261127` and
`tmp/qualification-work-aks/local-candidate-20261127` use `workers=2`; their
historical `fair_performance_comparison=true` flags are invalid. Treat those
reports as distributed diagnostics only. The JSON artifacts are retained
unchanged, and the claim gate now rejects any report whose worker count is not
zero, regardless of its stored fairness or publication flags.

### Local Parquet read-buffer experiment

`scale_504m.py` accepts a bounded `--local-parquet-buffer-capacity` setting:
8192, 16384, 24576, 32768, or 65536 bytes. The runtime default is 32768 bytes;
the other four capacities are opt-in experiments. This controls the `BufReader`
capacity for each active local Parquet reader; it does not change Delta batch
size or reader parallelism.
Because `BufReader` reads ahead, this capacity can make local bytes read exceed
the logical Parquet ranges consumed. Relative to the default, 8 KiB, 16 KiB,
and 24 KiB bound less read-ahead, while 64 KiB doubles it. Compare capacities
on the same image and 504M Delta snapshot with:

```powershell
& engine/qualification/venv/Scripts/python.exe engine/qualification/local_parquet_buffer_compare.py `
  --docker-image kaveon-engine:qualification `
  --repetitions 5 `
  --output tmp/qualification-matched/local-parquet-buffer
```

The runner rotates all five capacities and fixes the query to `sum_by_country`,
batch size to 8192 rows, reader cap to 2, local parallelism to 4, parallel
aggregation off, and both engines to 4 CPUs/8 GiB. It rotates the starting
capacity, checks the active-file
manifest, exact Trino 483 rows/schema, and records local read calls/bytes/time,
Parquet CPU/residual, and container resource samples. It rotates the first
capacity to reduce order bias. Treat all larger
capacities with the same image, snapshot and query. On the current local 504M
grouped-SUM experiment (three warm samples per capacity, rotated order), the
medians were 27.40 s at 8 KiB, 20.22 s at 16 KiB, 18.74 s at 32 KiB and 29.97 s
at 64 KiB. Exact result/schema checks passed. The 32 KiB setting reduced local
read calls from about 121k to 51.6k without a material memory increase; 64 KiB
was slower. The runtime default is 32 KiB for local Parquet reads. These are
local candidate measurements from a dirty source tree and one query shape; they
do not establish a general or distributed performance claim. Requalify on a
clean immutable build before broadening the claim.

### Local Delta read-ahead concurrency

For the narrow direct local-Delta grouped-SUM path, `--local-delta-parallel-readers`
opts into at most four source-reader threads. The reader cap is independent of
`--local-parallelism`: readers can block on local I/O while aggregate CPU lanes
remain at their separately configured limit. Every queued Arrow batch reserves
from the query memory pool, and scan telemetry records the actual maximum
overlap. The override applies only to eligible direct scans of 2–256 files; it
does not change distributed worker task parallelism or enable other query shapes.

Compare cap 1 and cap 4 by changing only this setting, keeping the same image,
snapshot, query, batch size, Parquet buffer, CPU/memory limits, and cache policy.
On the current local 504M-row grouped-SUM run with the 32 KiB default read
buffer, three warm samples had medians of 33.14 s at cap 1 and 18.55 s at cap 4,
with exact result and schema parity. Cap 8 did not improve over cap 4 and is no
longer supported. These runs are local candidate evidence from a dirty source
tree; they are coordinator-only and filesystem-cache sensitive, not a
distributed or release-performance claim. For example:

```powershell
& engine/qualification/venv/Scripts/python.exe engine/qualification/scale_504m.py `
  --docker-image kaveon-engine:range-reader-current-source `
  --query-id sum_by_country `
  --warmups 1 --repetitions 3 `
  --local-parallelism 4 --local-delta-parallel-readers 4 `
  --delta-batch-size 8192 --local-parquet-buffer-capacity 8192 `
  --output tmp/qualification-matched/local-delta-readers-4
```

This is an experiment, not a production default. Retain exact result/schema
checks, observed reader overlap, CPU and memory samples, bytes/read timing, and
the immutable image and input manifest for both caps. Keep the current default
at one unless repeated comparable evidence supports a change.

The distributed runner applies the same bounded read-ahead inside each worker
task; it does not replace worker-level partitioning. On the local 504M-row,
126-file Delta snapshot, four workers, 4 CPU/8 GiB per engine, and Trino 483,
two cap-1 and two cap-2 `sum_by_pair` runs all returned exact schema and rows.
Cap 2 observed two overlapping readers on every scan task and reduced Kaveon’s
pooled median from 11.10 s to 9.44 s. Its pooled Trino median was 9.49 s, with
the two run-group comparisons crossing in opposite directions; host page-cache
state is uncontrolled, so this is near-parity evidence, not a speedup claim.
For `sum_by_country`, cap 2 measured 7.18 s versus Trino at 2.58 s, so the
workload remains materially slower. Cap 4 was slower than cap 2 on both
shapes: `sum_by_pair` measured 10.43 s vs Trino at 9.53 s, and
`sum_by_country` measured 7.60 s vs 2.21 s. Cap 2 is the best tested setting
for these two shapes, but remains opt-in; keep the runtime default at one
pending controlled cache-state qualification across more query shapes. The
distributed runner fails a cap-greater-than-one run if telemetry does not
confirm observed reader overlap:

A four-worker cap-2 sweep on image
`sha256:b499cba7c26600d7cc201d99dc33fac96461757b10183d82353cdb0060c0f595`
compared Delta batches of 8K, 16K, 32K, and 64K for `sum_by_country`. All runs
matched Trino 483 exactly. A follow-up alternating 8K/64K comparison produced
pooled Kaveon medians of 7.31 s and 7.38 s, respectively, across nine measured
samples per setting. The difference is within observed run variation; keep the
default batch size unchanged.

`distributed_504m.py --local-delta-parallel-aggregation` records and enables
the optional per-worker partial-aggregate path. With four workers and cap-2
readers, it was slower on `sum_by_country` (8.03 s vs the serial path's recent
7.18–7.38 s range). For `sum_by_pair`, an alternating two-run-per-setting
comparison varied in both directions: serial medians were 8.90 s and 9.33 s;
parallel medians were 9.16 s and 8.56 s. All outputs matched exactly, but the
sample count and order sensitivity do not establish a win. Keep partial
aggregation opt-in and the distributed runner default serial.

With cap 2 on `sum_by_country`, changing the local Parquet read buffer from
32 KiB to 16 KiB reduced bytes fetched from 1.689 GB to 1.161 GB, but raised
read calls from 51,492 to 70,734. Summed worker read time was essentially
unchanged, while Kaveon latency regressed from 7.18 s to 7.87 s. An instrumented
cap-2 run attributed about 0.92 s CPU to local reads and 6.37 s CPU to Parquet
`next_batch` across the eight scan tasks; cumulative wall counters overlap and
must not be added. This points the next investigation toward decode and scan
CPU, not toward treating fewer fetched bytes as a latency win. The instrumented
run is diagnostic and excluded from performance samples.

`distributed_504m.py --adaptive-local-parquet-buffer` remains opt-in. A
projection narrower than half the physical columns uses an 8 KiB reader buffer,
whether or not the scan has a predicate; unknown and full-width projections
keep 32 KiB. Current-source 504M-row Delta screens verified the adaptive path
on `sum_by_surface`, `sum_by_country`, and `sum_by_pair`, against the same
126-file snapshot in Trino 483. Every sample returned exact rows and schema.
Against matched fixed-32 KiB Kaveon screens, the buffer effect was mixed:
`sum_by_surface` improved from 1.450 s to 1.413 s warm and 1.641 s to 1.587 s
guest-cold; `sum_by_country` improved warm from 1.741 s to 1.637 s but regressed
guest-cold from 1.920 s to 1.970 s; `sum_by_pair` regressed warm from 4.328 s to
4.418 s and improved guest-cold from 4.991 s to 4.872 s. Adaptive Kaveon was
still slower than Trino on `sum_by_surface`, while it won the measured medians
for the other two query shapes. These short sequential screens are not a stable
cross-workload result, so the adaptive policy remains opt-in and is not a
default recommendation. Full profile, resource, snapshot, and result evidence:
`docs/engineering/evidence/engine-504m-adaptive-projection-buffer-2027-01-02.json`.
The runner refuses to combine the adaptive flag with the fixed
`--local-parquet-buffer-capacity` override. Its receipt records a null fixed
capacity and `adaptive_local_parquet_buffer: true` when the heuristic is used,
so it cannot be mistaken for a fixed 32 KiB run.

Utf8View remains a separate opt-in representation experiment. Two exact
distributed country-query runs at cap 2 measured 6.45 s and 6.95 s, against a
single non-Utf8View cap-2 run at 7.18 s; the pair query with Utf8View measured
11.10 s versus Trino at 9.32 s. Cache and run-order variation prevent a
repeatable cross-shape gain claim, so do not enable it as a default based on
these observations.

```powershell
& engine/qualification/venv/Scripts/python.exe engine/qualification/distributed_504m.py `
  --docker-image kaveon-engine:delta-reader-telemetry-20261129 `
  --query-id sum_by_pair --worker-count 4 `
  --coordinator-cpu 1 --coordinator-memory-gib 2 `
  --local-parallelism 1 --local-delta-parallel-readers 2 `
  --output tmp/qualification-trino-sql-parity/504m-distributed-read-ahead
```

The image tag above identifies a local dirty-tree candidate, not a release.
Use a new immutable image tag and output directory for each qualification run.

Use `--query-id checksum_by_surface` to compare ordered groups, row counts
and the hexadecimal checksum of user IDs. This measures the aggregate itself.
A matching checksum does not prove that two input datasets are identical.
Keep the same pinned snapshot and compare the returned rows and schema.

The distributed runner includes two exact DISTINCT workloads. Use
`count_distinct_user_id` for the whole table. Repeat with
`--query-id distinct_users_by_surface` and a fresh output directory for the
grouped case. The second query returns every surface in key order. A user who
appears on two surfaces contributes to both counts, so their sum can exceed
the global count. Check the reference rows and schema in both runs. Compare
per-task memory and exchange bytes separately because the grouped query
exchanges distinct pairs.

Run the same command with `--exchange-compression off` (default) and
`--exchange-compression lz4` in separate output directories. The runner verifies
the setting on every Kaveon container. The report's `initial_exchange_bytes`
sums encoded IPC bytes across tasks for the initial query only. HTTP overhead
and decoded batch memory are excluded. Use `--require-balanced-exchange` only
for a fully consumed exchange with one fetch per output. It rejects missing or
truncated task metrics, zero output and unequal byte totals. Repeated fetches,
retries or early termination can legitimately change the totals.

```powershell
& engine/qualification/venv/Scripts/python.exe engine/qualification/distributed_504m.py `
  --docker-image kaveon-engine:qualification-candidate `
  --query-id count_distinct_user_id --worker-count 4 `
  --coordinator-cpu 0.25 --coordinator-memory-gib 2 `
  --delta-batch-size 16384 --local-parquet-buffer-capacity 8192 `
  --warmups 1 --repetitions 3 --cold-repetitions 3 `
  --engine-data-docker-volume --trino-data-docker-volume `
  --output tmp/qualification-matched/504m-count-distinct
```

To collect additional guest page-cache-evicted samples, use both isolated
named-volume flags and `--cold-repetitions 3`. Before each engine sample, a
helper mounted read-only on that run's temporary volume issues
`POSIX_FADV_DONTNEED` for its files and measures residency with `mincore`. The
run fails closed if more than 1% of the page-rounded file bytes remain resident. This
avoids flushing the Docker VM's global page cache. These are local Linux guest
page-cache measurements; Docker Desktop host, filesystem, and storage-device
caches are outside `mincore` visibility and may remain warm. They do not model
ADLS or cloud-storage cold starts.

### Local Delta build-key filter comparison

Use `runtime_filter_image_compare.py` to compare the same immutable image with
the local HashJoin filter off and on. The opt-in fixture is separate
from the standard same-file workload: fact rows are sorted into contiguous
customer-key blocks, and a dimension attribute selects every 997th key. The SQL
filters on `segment`, not on the join key, so the optimizer cannot substitute a
literal key predicate. Both toggle states read the same retained Delta snapshot; each
same-files run checks exact rows and schema against Trino 483 and records the
plan and scan counters. The runner alternates toggle order and uses one warmup
plus one measured execution per toggle per round.

After the local runtime-filter implementation is built, run:

```powershell
& engine/qualification/venv/Scripts/python.exe engine/qualification/runtime_filter_image_compare.py `
  --image kaveon-engine:runtime-filter `
  --rows 5000000 --customers 10000 --repetitions 5 `
  --output tmp/qualification-matched/runtime-filter-image-compare
```

The runner resolves and rechecks one immutable image ID for every invocation.
The first invocation creates
the fixture, then the comparison reuses its run ID. If filter-on applies the
filter but prunes no row groups, that is a no-benefit signal for this layout,
not a correctness failure. Inspect `report.json` for exact result hash/schema,
per-run plans, runtime-filter counts, row-group pruning, scan rows and latency.

## Benchmarks and shutdown

The six-query million-row workload is an optimization diagnostic. For the broader
publication gate (count, arithmetic projection, low/medium/high-cardinality groups,
multiple aggregates and grouped join), use the declared scale and repetitions:

For an exact before/after replay, take the `run` value from a prior report and pass
it to `--dataset-run` with the same `--rows` and `--customers` values. The runner
checks both Parquet row counts, reads the existing files without rewriting them,
and records their SHA-256 hashes. It recreates only that run's disposable Trino
schema. Keep the before and after reports so both executions can be checked against
the same fixture bytes.

```powershell
& engine/qualification/venv/Scripts/python.exe engine/qualification/same_files.py --docker-image kaveon-engine:qualification --suite extended --rows 5000000 --customers 100000 --warmups 5 --repetitions 30 --local-parallelism 4 --throughput-rounds 6 --throughput-repeats 10 --concurrency 4 --output tmp/qualification-extended
```

Smaller or shorter runs remain useful for correctness diagnostics, but cannot set
the performance target flag. Retain per-query and per-round results and satisfy
the remaining hardware, configuration and reporting requirements in the benchmark
protocol before publishing a performance claim.

```powershell
# Check that Criterion workloads execute, without publishing timing claims.
cargo bench --locked --manifest-path engine/Cargo.toml -p kaveon-storage --bench storage -- --test
cargo bench --locked --manifest-path engine/Cargo.toml -p kaveon-exec --bench aggregate -- --test

# Stop reference services; retain their data and installed images.
docker compose -f engine/qualification/compose.yml stop
```

For performance work follow the [benchmark protocol](../benches/README.md).
The proposed 1.90× metric, fail-closed evaluator, cache policy and AKS boundary
were defined in the 1.90× proposal, now the history section of the benchmark program, which supersedes it for every published number.
When local Docker/WSL is unavailable, the three-worker AKS path is defined by
the [resource-matched Trino chart](../../infra/helm/kaveon-trino-benchmark/README.md).
It builds the same extended fixture, records DuckDB result hashes, verifies the
immutable ADLS objects, alternates exclusive Kaveon/Trino leases on the existing
nodes, and evaluates the resulting report with `benchmarks.sql.gates.trino_cloud_claim_gate`.
Expand qualification to typed numeric semantics, randomized/property cases,
cloud snapshots, constrained memory, concurrency, skew, worker loss, retries,
and cancellation before making production-readiness claims.

The fault/pressure verifier's `current` profile targets the current
`OpenSource.public` catalog and its documented showcase row counts. Use it for
the current AKS deployment; `nyc` and `medallion` remain compatibility profiles
for older fixtures:

```powershell
python scripts/qualify-aks-fault-pressure.py `
  --context kaveon-aks --namespace kaveon --profile current `
  --output tmp/aks-fault-pressure/report.json
```

## Combined Engine publication gate

`comparison_gate.py` combines two independent reports and fails closed. The
analytics input is the `report.json` emitted by `same_files.py`. The transaction
input must be emitted by a resource-matched KaveonDB transaction runner and contain:

- `resources_matched`, `publication_workload_gate`, and `correctness_passed` set
  to true;
- at least 30 measured, correctness-checked samples for `point_read`, `insert`,
  `update`, `delete`, `conflicting_update`, and `multi_record_commit`;
- a deterministic `state_sha256` for each operation;
- `kaveon_over_reference_qps` greater than 1.0 and
  `kaveon_over_reference_p95_ratio` below 1.0.

The reference runner is an explicitly selected comparison implementation; it
is not a Kaveon authority and does not provision or require PostgreSQL. Legacy
reports containing the old PostgreSQL-named fields remain readable for
historical analysis, but they cannot authorize a release.

Run the evaluator even when one service is unavailable; omitted inputs are
reported as `pending` and the process returns exit code 2 instead of manufacturing
a result:

```powershell
& engine/qualification/venv/Scripts/python.exe engine/qualification/comparison_gate.py `
  --analytics tmp/qualification-extended/report.json `
  --transactions tmp/qualification-transactions/report.json `
  --output tmp/qualification-combined/report.json
```

The combined report claims only the declared workloads. It cannot establish
general superiority over any other engine. KaveonDB's product transaction
surface is the authority; this gate measures only the declared operations and
does not imply PostgreSQL compatibility.

### Native multi-catalog federation (local)

`native_multicatalog.py` compares five cross-catalog join/query shapes against
Trino 483 using the same TPC-H Tiny Parquet files and two independently
registered native catalogs. `--order-file-copies 64` scales the orders side to
960,000 rows so the query matrix must execute on both workers. Add
`--delta-table customer` to wrap the customer Parquet file in a minimal Delta
v1 transaction log for Kaveon while Trino Hive reads the same active Parquet
file. The report records data-file hashes, the Delta-log hash, worker task
evidence, and exact result/schema comparisons. For example:

```powershell
python benchmarks/tpch/native_multicatalog.py `
  --engine-image sha256:<immutable-engine-image-id> `
  --trino-image trinodb/trino:483 `
  --workers 2 `
  --order-file-copies 64 `
  --delta-table customer `
  --output tmp/native-multicatalog/report.json
```

This is local Docker evidence for native local-storage catalogs. It does not
qualify SQL-source passthrough federation, remote object storage, AKS, or cloud
resource behavior.

### Distributed execution evidence

`aks_distributed_compare.py` is the reproducible multi-worker publication
harness. It targets a separate `kaveon-benchmark` Engine release and refuses
the production `kaveon-coordinator` / `kaveon-worker` StatefulSets. It verifies
the production release is Ready before the run, captures its object identity,
replica counts and pod-template hashes, and checks that they remain unchanged
afterward. The benchmark coordinator and workers must use benchmark-only AKS
node pools; any unrelated workload on measured worker nodes invalidates the
run. Do not point this harness at production compute or treat a run that
overlaps Studio/504M production traffic as valid comparison evidence. Each
successful query retains p50/median, p95 and p99 latency, and the report
includes aggregate throughput plus Kaveon task evidence by stage.
Latency ends when the client has received every result page. Kaveon query-history
lookups and record deletion are harness bookkeeping and are excluded from that
latency; history is collected after the timed result delivery, and throughput
batch cleanup is dispatched concurrently and awaited after its measured window.
Exact-result validation gates successful samples, but its local hashing time is
outside the QPS denominator. The report records end-to-end client QPS rather than
claiming that number is engine-only throughput.
The task evidence records CPU time and compute wall/queue time, peak query and
spill memory, exchange input/output bytes, payload counts, Arrow decode/encode
time, hash/copy time, copy allocations/bytes, and spill bytes/runs/compactions.
Missing task metrics remain visible through `tasks_with_metrics` and
`tasks_with_cpu`; they are not inferred.
Per-query `resource_use` summaries normalize Kaveon task CPU to milliseconds
per measured statement and retain Trino REST CPU, peak-memory, spill, and input
distributions alongside their native boundaries. Kaveon peak memory is labeled
as the largest single task peak; it is not added across tasks and presented as
a query-wide peak. These runtime counters are not billed Azure currency cost.

#### 504M-row Delta profile

The existing 504M-row Delta snapshot uses the same isolated AKS runner, with a
manifest generated from its verified local mirror by
`aks_504m_manifest.py`. Manifest generation computes expected DuckDB result
hashes and object identities; it does not execute either comparison engine or
upload the source data. The AKS runner verifies the declared ADLS objects with
the configured workload identity before measurement. Follow the deployment,
preflight, Job, and cleanup procedure in
[`infra/helm/kaveon-trino-benchmark/README.md`](../../infra/helm/kaveon-trino-benchmark/README.md).

The frozen profile uses two workers and five alternating engine rounds. For
each query and engine it records five activation-first observations and twenty
steady-state latency observations, plus five full-corpus throughput rounds at
concurrency four. The activation-first observations are not proof of cold
storage-cache state; the report labels that limitation. Every latency and
throughput result must match the manifest's exact ordered rows and result hash.
The runner reports the 504M performance target as met only when every declared
query beats Trino on both median and p95 latency and exact-result corpus
throughput is strictly higher; a ratio equal to `target_ratio: 1.0` is parity,
not a win. This is a deliberately strict result for the full declared query
set. The final label also requires a ready preflight, exact ADLS-object
verification, the complete stock Trino client contract, both unauthenticated
request refusals, unchanged production Kaveon state, and successful benchmark
restoration. A performance claim still requires the reference version,
immutable image IDs, task resources, and a completed fault/recovery
qualification report.

The placement check records stable controller identities
(`namespace/kind/name`) and node placements. Production coordinator and worker
queries are not visible as Kubernetes co-tenants, which is why the benchmark
uses a separate Engine release and dedicated nodes instead of assuming a clean
pod list proves the live Engine is idle.

This harness does not itself kill a worker. Before publishing a distributed
result, attach the report from `scripts/qualify-aks-fault-pressure.py` to prove
worker retry, active-query cancellation cleanup, and exact-result recovery. The comparison report records these
gates explicitly as `verification_gates`: hash aggregate/join spill remains
open because those operators fail closed at the memory limit, and coordinator
restart cleanup remains open until retained exchange chunks reach zero.
These gates prevent a latency or throughput report from being interpreted as
Trino-class fault-tolerant execution.

To produce one fail-closed AKS qualification artifact after both runs complete:

```powershell
python scripts/merge-aks-distributed-qualification.py `
  --comparison tmp/qualification-trino-publication/report.json `
  --fault-pressure docs/engineering/engine-aks-fault-pressure-validation-2026-09-10.json `
  --output tmp/qualification-trino-publication/distributed-qualification.json
```

The merged schema has independent gates for exact results, concurrency, worker
retry, worker spill cleanup, coordinator restart cleanup, and pod memory. It
also carries p50/p95/p99 latency and measured CPU, memory, exchange, spill, and
admission counters. Exit code 2 means diagnostics were produced but at least
one release gate remains open. The output also contains a machine-checked
`slo` object and `gates.distributed_execution_slo`; missing cancellation,
image-binding, latency, or reliability evidence is deliberately false rather
than inferred.

### Track 1 distributed execution SLO

The merged artifact is also the SLO evidence record for the declared image and
workload. The release SLO is deliberately bounded rather than a claim about
arbitrary data or hardware:

* every accepted statement must return its expected typed result (100% exact
  result success; admission refusals are counted separately in the `slo`
  object and excluded from the accepted-query denominator);
* at least 99.9% of accepted statements in the five-minute mixed-workload
  window must complete successfully, with no silent mismatches;
* p50, p95, p99, maximum latency, and successful exact-result QPS must be
  present in the report; the 1.90x Trino throughput objective is a separate
  comparison gate;
* worker-loss retry, cancellation cleanup, and bounded memory/spill evidence
  must be present and pass, including zero retained temporary files after the
  cleanup checks.

Missing samples, task metrics, image/configuration binding, or any required
failure/recovery evidence leaves the SLO pending. A passing local unit suite or
an isolated latency sample cannot satisfy this SLO. The current report merger
accepts both the legacy nested fault-pressure schema and the current live
runner schema, including per-request admission-refusal counts. It does not
claim a release SLO when the comparison and fault-pressure reports carry
different Engine image digests; live evidence is cross-bound before the gate
can pass. It also does not claim coordinator-loss survival, sustained network-pressure,
cloud-storage fault injection, longer endurance, or upgrade/rollback evidence;
those remain explicit Track 1 blockers.

#### Local worker-loss qualification image binding

The opt-in `docker_worker_loss.py` gate is bound to one immutable Engine image
digest. Obtain the image ID from `docker image inspect` for the exact image
under qualification, then pass it with `--expected-image-id` followed by
`sha256:` and 64 lowercase hexadecimal digits. Before health checks, query
submission, or any container action, the gate inspects the coordinator and both
workers and requires each container's resolved `.Image` ID to match exactly. A
mutable tag such as `latest` is rejected; the sanitized report records the
accepted digest as `engine_image_id`.

Example (replace the placeholder with the inspected image ID and use a safe,
read-only query with known exact rows):

```powershell
python engine/qualification/docker_worker_loss.py `
  --compose-file engine/qualification/worker-loss-isolated.compose.yml `
  --compose-project kaveon-worker-loss `
  --target-worker worker-1 `
  --expected-image-id sha256:REPLACE_WITH_64_HEX_DIGITS `
  --sql "SELECT ..." --expected-rows '[[...]]' `
  --probe-sql "SELECT ..." --probe-expected-rows '[[...]]' `
  --confirm-worker-loss `
  --report tmp/qualification/worker-loss.json
```

This is a local fault-injection gate: `--confirm-worker-loss` stops one
validated worker. Do not run it against shared or production containers.

For an isolated local topology, first materialize the deterministic four-file
Parquet fixture. The setup command checks the requested loopback port before
writing fixture files; if that port is occupied it exits without invoking
Docker. It preserves unrelated files under `tmp/worker-loss-isolated/lake`.

```powershell
$env:KAVEON_WORKER_LOSS_PORT = "18187"
python engine/qualification/worker_loss_fixture.py
docker compose --project-name kaveon-worker-loss `
  -f engine/qualification/worker-loss-isolated.compose.yml up -d
```

The generated `tmp/worker-loss-isolated/lake/worker-loss-fixture/manifest.json`
contains the exact registration SQL, query/probe SQL, expected rows and column
schemas, and SHA-256 for each Parquet file. Register the table with the SQL
statement in `registration_sql` before running the gate. The default gate URL
uses `KAVEON_WORKER_LOSS_PORT`; set `KAVEON_WORKER_LOSS_URL` or pass `--url`
when the coordinator is exposed at a different loopback origin. Choose an
unused port before `docker compose up`; the fixture command refuses a port
already in use.

The isolated Compose profile uses the same port variable and only exposes the
coordinator on `127.0.0.1`. After collecting evidence, stop only this named
project:

```powershell
docker compose --project-name kaveon-worker-loss `
  -f engine/qualification/worker-loss-isolated.compose.yml down
```

The worker-loss gate still requires `--confirm-worker-loss` and validates the
exact Compose project, checkout labels, worker IDs, and immutable image digest
before any container stop. The isolated profile gives the coordinator and each
worker separate host-mounted exchange and spill roots under
`tmp/worker-loss-isolated/runtime/`. Fixture setup refuses dirty roots before
Compose starts; the gate checks them again before submitting a query. Its
report records exact active/compatible worker counts after restart and requires
zero retained exchange and spill files after the post-fault probe. A sampled
`spill_observed: false` means this injected query did not demonstrate spilling;
it is not evidence that a spill-cleanup path was exercised. Keep the separate
forced-spill/cancel qualification for that claim.

Long publication runs also write an atomic `<report>.progress.json` sidecar
after startup and after each engine round. It contains only bounded progress
metadata (current engine/round, completed rounds, and throughput counts); it is
operational visibility, not claim evidence. The complete report remains the
only artifact accepted by the claim gate.

The local pressure runner's grouped case is an exact bounded-completion check;
it does not require a filesystem spill sample because the current final
aggregate emits bounded batches and may finish without spilling. Forced
distributed aggregate spill and cleanup are covered separately by the server
differential test `a_distributed_grouped_aggregate_under_spill_matches_the_local_result`.
The pressure profile still requires deliberate rejection for window memory,
oversized string expansion, and an exhausted disk-spill quota.

The coordinator result-cache SLO is a separate Track 1 gate. It is not implied
by the distributed execution SLO or by the local cache test suite. The AKS
record in `docs/qualification/cache-slo-aks-2026-10-13.json` qualifies the
declared row-result workload: exact warm-hit parity, 20/20 warm hits, latency
percentiles, hit metrics, bypass, clear, authorization scope, and
restart-to-miss all pass on the deployed image. Shared cross-coordinator
invalidation, TTL-expiry evidence, and cache-backed transactional reads remain
outside that qualification and must not be claimed from it.

`transaction_compare.py` now produces the transaction input for the product SQL
facade. It executes point read, insert, update, delete, conflicting update, and a
three-record commit against identical logical records. PostgreSQL stores the
fixture in a fresh disposable table; Kaveon uses a random ID prefix. Every timed
operation is followed by a canonical `(id, revision, document_sha256)` state
comparison. Runs alternate engine order and record individual latency samples.

Both services must run in containers with identical CPU, memory, swap, affinity,
and quota settings. Credentials are read from environment variables and are not
written to the report:

Build the image from the exact commit under test. Start it with
`KAVEON_PRODUCT_TRANSACTIONS_ENABLED=true`, the three
`KAVEON_PRODUCT_ADLS_{ACCOUNT,CONTAINER,PREFIX}` values, its normal authenticated
security configuration, and a read/write ADLS identity. Start PostgreSQL with
the same Docker CPU and memory flags as the Kaveon container. Confirm both names
are running with `docker inspect` before invoking the runner.

```powershell
$env:KAVEON_QUALIFICATION_TOKEN = "<disposable qualification token>"
$env:KAVEON_QUALIFICATION_POSTGRES_DSN = "host=127.0.0.1 port=15432 dbname=qualification user=qualification password=<local fixture password>"
& engine/qualification/venv/Scripts/python.exe engine/qualification/transaction_compare.py `
  --kaveon-url https://127.0.0.1:18443 --ca-cert tmp/kaveon-ca.crt `
  --kaveon-container kaveon-transaction-benchmark `
  --postgres-container kaveon-postgres-benchmark `
  --warmups 5 --repetitions 30 `
  --output tmp/qualification-transactions/report.json
```

Point reads use only authenticated `GET /v1/product/{kind}/{id}`; the timed path
never opens a transaction or filters the complete `BEGIN` snapshot. A missing,
unauthorized, disabled, or malformed endpoint sets `bounded_point_read: false`,
clears its samples, and returns exit code 2. `comparison_gate.py` independently
requires that flag. A complete correctness and publication-scale run returns
zero, but only the combined gate may decide whether the measured PostgreSQL
throughput and p95 targets were met.
## Offline immutable table-publication rehearsal

`table_publication_rehearsal.py` verifies a captured table-publication report
without contacting Azure, AKS, ADLS, or PostgreSQL. It checks object and
manifest digests, replay/conflict/head-preservation evidence, and restart
journal recovery. Reports must explicitly set `mutations_enabled` to `false`.

```powershell
python engine/qualification/table_publication_rehearsal.py `
  --report tmp/table-publication/rehearsal.json `
  --output tmp/table-publication/verification.json
```

The command exits `0` only for a complete passing report and `2` for invalid
or incomplete evidence. It is a verification gate, not a live deployment or
mutation command.
