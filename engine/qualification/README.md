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

With a running, ready Kaveon coordinator and Trino 483, compare the forty-two
read-only statements in [the client corpus](fixtures/trino-client-contract.json).
They use inline values. Kaveon needs an accessible default catalog and schema.
For a local Kaveon coordinator on port 8081 and the reference Compose service,
run this command with the qualification Python environment active.

```powershell
python engine/qualification/trino_client_contract.py --kaveon http://127.0.0.1:8081 --trino http://127.0.0.1:18080
```

For a host process, add `--kaveon-binary <path-to-the-serving-kaveon-server>` so
the report records the executable SHA-256. The runner also records the fixture
digest, the Engine health/readiness response, harness revision and dirty-worktree
state. For a live AKS endpoint, the Work AKS client-contract workflow records the
Engine pod's immutable image digest and attaches it to the report. A mutable tag
is not sufficient build identity.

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
comparison and emits stable JSON encodings for non-finite floats and binary
values in reports. For the missing-column case it checks the error name,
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
python engine/qualification/trino_sql_parity.py `
  --kaveon http://127.0.0.1:8081 `
  --trino http://127.0.0.1:18080 `
  --kaveon-image-id sha256:<64-lowercase-hex-digits> `
  --output tmp/qualification-trino-sql-parity/report.json
```

The report records each fixture name, digest, and case count. To run the full
checked-in corpus, the default command above is sufficient; the equivalent
explicit fixture list is:

```powershell
python engine/qualification/trino_sql_parity.py `
  --kaveon http://127.0.0.1:8081 `
  --trino http://127.0.0.1:18080 `
  --fixture engine/qualification/fixtures/trino-sql-parity.json `
  --fixture engine/qualification/fixtures/trino-relational-parity.json `
  --kaveon-image-id sha256:<64-lowercase-hex-digits> `
  --output tmp/qualification-trino-sql-parity/full-sql-parity.json
```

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
& engine/qualification/venv/Scripts/python.exe engine/qualification/trino_benchmark_preflight.py --docker-image kaveon-engine:qualification --output tmp/qualification-matched/preflight.json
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
8192 bytes (the unchanged default), 16384 bytes, 32768 bytes, or 65536 bytes
(all larger sizes are opt-in experiments). It controls the `BufReader` capacity
for each active local Parquet reader; it does not change Delta batch size or
reader parallelism.
Because `BufReader` reads ahead, this capacity can make local bytes read exceed
the logical Parquet ranges consumed. The 16 KiB trial doubles the per-reader
read-ahead bound over default; 32 KiB is four times and 64 KiB is eight times
the default. No capacity is selected automatically. Compare capacities
on the same image and 504M Delta snapshot with:

```powershell
& engine/qualification/venv/Scripts/python.exe engine/qualification/local_parquet_buffer_compare.py `
  --docker-image kaveon-engine:qualification `
  --repetitions 5 `
  --output tmp/qualification-matched/local-parquet-buffer
```

The runner rotates all four capacities and fixes the query to `sum_by_country`,
batch size to 8192 rows, reader cap to 2, local parallelism to 4, parallel
aggregation off, and both engines to 4 CPUs/8 GiB. It rotates the starting
capacity, checks the active-file manifest, exact Trino 483 rows/schema, and
records local read calls/bytes/time, Parquet CPU/residual, and container
resource samples. It rotates the first capacity to reduce order bias. Treat
all larger capacities with the same image, snapshot and query. An earlier
comparison reported 27.40 s at 8 KiB, 20.22 s at 16 KiB, 18.74 s at 32 KiB
and 29.97 s at 64 KiB. A later source audit found that the Engine did not
consume the buffer-size setting during those runs: every local reader used the
standard 8 KiB `BufReader`. Those numbers are retained only as observations of
the effective 8 KiB path; they are not valid evidence for comparing buffer
sizes or choosing a default.

The corrected setting is wired into `CountingFile` and covered by storage unit
tests. On a new immutable release image, eight interleaved runs used the same
504M-row Delta snapshot, Trino 483, four CPUs/eight GiB, eight Delta readers
and 32K-row batches. Every run passed exact result and schema checks. This
initial result is superseded by the expanded comparison below. For `sum_1col`,
the first two invocations per setting had medians of 2.743 s at 8 KiB and
1.707 s at 32 KiB. For `sum_by_country`, they were 8.478 s and 8.477 s.

After an expanded comparison of four invocations and 20 measured samples per
setting, 32 KiB is now the local Parquet reader default. On this snapshot, the
`sum_1col` median fell from 2.679 s to 1.649 s (38.5%); its maximum sampled
Kaveon memory peak did not increase (25.8 MB at 8 KiB, 25.1 MB at 32 KiB).
For `sum_by_country`, the median changed from 8.345 s to 8.238 s (1.3%), with
maximum sampled memory peaks of 47.5 MB and 49.6 MB. All samples had exact
results and schemas. This is a local-file default supported by two query shapes
on one immutable dataset and a four-CPU/eight-GiB host; it does not establish a
distributed, remote-storage, or engine-wide performance claim. Requalify other
local file workloads before claiming a general benefit.

### Local Delta read-ahead concurrency

For the narrow direct local-Delta grouped-SUM path, `--local-delta-parallel-readers`
opts into at most eight source-reader threads. The reader cap is independent of
`--local-parallelism`: readers can block on local I/O while aggregate CPU lanes
remain at their separately configured limit. Every queued Arrow batch reserves
from the query memory pool, and scan telemetry records the actual maximum
overlap. The override applies only to eligible direct scans of 2–256 files; it
does not change distributed worker task parallelism or enable other query shapes.

Compare reader caps by changing only this setting, keeping the same image,
snapshot, query, batch size, Parquet buffer, CPU/memory limits, and cache policy.
On a local 504M-row grouped-SUM workload, increasing read-ahead above eight did
not improve the Kaveon-to-Trino latency ratio. Requests above eight are clamped
by the Engine. The qualification runner's Parquet read-buffer setting controls
the actual `BufReader` capacity used by local file readers. The Engine and
qualification-runner defaults are both 32 KiB. Local candidate results are
not a distributed or release-performance claim. For example:

```powershell
& engine/qualification/venv/Scripts/python.exe engine/qualification/scale_504m.py `
  --docker-image kaveon-engine:range-reader-current-source `
  --query-id sum_by_country `
  --warmups 1 --repetitions 3 `
  --local-parallelism 1 --local-delta-parallel-readers 8 `
  --delta-batch-size 32768 --local-parquet-buffer-capacity 32768 `
  --output tmp/qualification-matched/local-delta-readers-8
```

This is an experiment, not a production default. Retain exact result/schema
checks, observed reader overlap, CPU and memory samples, bytes/read timing, and
the immutable image and input manifest for both caps. Keep the current default
at one unless repeated comparable evidence supports a change.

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
nodes, and evaluates the resulting report with `trino_cloud_claim_gate.py`.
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

### Distributed execution evidence

`aks_distributed_compare.py` is the reproducible multi-worker publication
harness. Each successful query retains p50/median, p95 and p99 latency, and
the report includes aggregate throughput plus Kaveon task evidence by stage.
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

The co-tenant lease check records stable controller identities
(`namespace/kind/name`) instead of node-prefixed, restart-specific pod names.
Node placements are retained separately in each observation for audit. This
means an unrelated pod recreation or worker rescheduling cannot invalidate a
long comparison while a real workload appearing or disappearing still fails
closed.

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
