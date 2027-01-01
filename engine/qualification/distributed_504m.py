"""Run one resource-matched 504M Delta query against Trino 483.

The Engine coordinator and two or four workers share one isolated Docker
network and the exact staged Delta snapshot. Their combined limits equal the
single reference container's limits (4 CPU / 8 GiB by default). Optional Docker-volume flags
mount one or both engines on a temporary Linux volume; asymmetric mounts are
diagnostic only, while enabling both provides a matched local comparison. The
runner distinguishes distributed execution, exact metadata-only COUNT(*),
and explicitly opted-in precomputed context answers.
This is local evidence.
"""
from __future__ import annotations

import argparse
import contextlib
from concurrent.futures import ThreadPoolExecutor
import json
import math
import os
from pathlib import Path
import secrets
import shutil
import statistics
import subprocess
import sys
from threading import Barrier
import time
from typing import Any

import requests

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import scale_504m as scale  # noqa: E402

PAGE_CACHE_HELPER_IMAGE = "python@sha256:2f17fc044b579bab302c2e8054d3a686e2cb9a83de48e70534b94cd8ebbe06a9"
DISTINCT_USER_QUERY = {
    "id": "count_distinct_user_id",
    "sql": "SELECT COUNT(DISTINCT user_id) AS distinct_users FROM usage.kaveon_events_enriched",
}
CHECKSUM_BY_SURFACE = {
    "id": "checksum_by_surface",
    "sql": "SELECT surface, COUNT(*) AS n, to_hex(checksum(user_id)) AS digest "
           "FROM usage.kaveon_events_enriched GROUP BY surface ORDER BY surface",
}
DISTINCT_BY_SURFACE = {
    "id": "distinct_users_by_surface",
    "sql": "SELECT surface, COUNT(DISTINCT user_id) AS distinct_users "
           "FROM usage.kaveon_events_enriched GROUP BY surface ORDER BY surface",
}


def exchange_payload_totals(telemetry: dict[str, Any]) -> dict[str, int] | None:
    """Count encoded IPC bytes once per task, only with complete counters."""
    tasks = telemetry.get("tasks")
    if not tasks or telemetry.get("tasks_truncated") or len(tasks) != telemetry.get("task_count"):
        return None
    totals = {"exchange_input_bytes": 0, "exchange_output_bytes": 0}
    for task in tasks:
        execution = task.get("execution") or {}
        for field in totals:
            value = execution.get(field)
            if type(value) is not int or value < 0:
                return None
            totals[field] += value
    return totals


def fixture_query_specs() -> dict[str, dict[str, Any]]:
    """Load scale-fixture queries plus global and grouped DISTINCT workloads."""
    fixture = json.loads(scale.DEFAULT_FIXTURE.read_text(encoding="utf-8"))
    specs = {item["id"]: item for item in fixture["statements"]}
    specs.setdefault(DISTINCT_USER_QUERY["id"], DISTINCT_USER_QUERY)
    specs.setdefault(CHECKSUM_BY_SURFACE["id"], CHECKSUM_BY_SURFACE)
    specs.setdefault(DISTINCT_BY_SURFACE["id"], DISTINCT_BY_SURFACE)
    return specs


def node_shape(worker_count: int, coordinator_cpus: float, coordinator_memory_gib: float, capacity: int = 1) -> list[dict[str, Any]]:
    if capacity not in (1, 2):
        raise ValueError("capacity multiplier must be 1 or 2")
    total_memory_bytes = capacity * scale.MEMORY_LIMIT
    coordinator_memory_bytes = int(coordinator_memory_gib * 1024**3)
    return [
        {"node": "coordinator", "cpus": coordinator_cpus, "memory_bytes": coordinator_memory_bytes},
        *[
            {
                "node": f"worker-{index + 1}",
                "cpus": (capacity * scale.CPU_LIMIT - coordinator_cpus) / worker_count,
                "memory_bytes": (total_memory_bytes - coordinator_memory_bytes) // worker_count,
            }
            for index in range(worker_count)
        ],
    ]


def docker_json(*args: str) -> Any:
    return json.loads(subprocess.check_output(["docker", *args], text=True))


def validate_existing_trino_lake_mount(
    container_info: dict[str, Any], expected_root: Path,
) -> dict[str, str]:
    """Fail closed unless the reused Trino sees this checkout's staged lake."""
    mounts = container_info.get("Mounts")
    mount = next(
        (item for item in mounts or []
         if isinstance(item, dict) and item.get("Destination") == "/qualification-lake"),
        None,
    )
    if not mount or mount.get("Type") != "bind" or mount.get("RW") is not False:
        raise RuntimeError(
            "Existing Trino must mount /qualification-lake as a read-only host bind; "
            f"found {mount!r}"
        )
    source = mount.get("Source")
    if not isinstance(source, str) or not source:
        raise RuntimeError("Existing Trino /qualification-lake mount has no host source")
    try:
        actual_root = Path(source).resolve(strict=True)
        wanted_root = expected_root.resolve(strict=True)
    except OSError as error:
        raise RuntimeError(f"Cannot resolve the Trino or expected lake mount: {error}") from error
    if actual_root != wanted_root:
        raise RuntimeError(
            "Existing Trino is mounted from a different checkout and cannot see this run's staged files. "
            f"Expected {wanted_root}; found {actual_root}. Use both "
            "--engine-data-docker-volume and --trino-data-docker-volume for an isolated shared volume."
        )
    return {"type": "bind", "source": str(actual_root), "destination": "/qualification-lake", "read_only": True}


def wait_cluster(base: str, names: list[str], expected_workers: int, timeout: int = 120) -> dict[str, Any]:
    deadline = time.monotonic() + timeout
    last: Any = None
    while time.monotonic() < deadline:
        for name in names:
            state = subprocess.run(["docker", "inspect", "-f", "{{.State.Running}}", name], capture_output=True, text=True)
            if state.returncode or state.stdout.strip() != "true":
                logs = subprocess.run(["docker", "logs", "--tail", "60", name], capture_output=True, text=True)
                raise RuntimeError(f"Engine node {name} stopped before cluster readiness:\n{logs.stdout}\n{logs.stderr}")
        try:
            response = requests.get(base + "/v1/cluster", timeout=3)
            response.raise_for_status()
            last = response.json()
            if last.get("active_workers") == expected_workers:
                return last
        except requests.RequestException as error:
            last = str(error)
        time.sleep(0.5)
    raise TimeoutError(f"Engine cluster did not register {expected_workers} workers; last response: {last}")


def wait_catalog_compatible_workers(base: str, expected_workers: int, timeout: int = 120) -> dict[str, Any]:
    """Wait until every benchmark worker has the table snapshot being queried."""
    deadline = time.monotonic() + timeout
    last: Any = None
    while time.monotonic() < deadline:
        try:
            response = requests.get(base + "/v1/cluster", timeout=3)
            response.raise_for_status()
            last = response.json()
            if (last.get("active_workers") == expected_workers
                    and last.get("compatible_workers") == expected_workers):
                return last
        except requests.RequestException as error:
            last = str(error)
        time.sleep(0.5)
    active = last.get("active_workers") if isinstance(last, dict) else None
    compatible = last.get("compatible_workers") if isinstance(last, dict) else None
    raise TimeoutError(
        f"Engine workers did not all adopt the benchmark catalog snapshot: "
        f"active={active}, compatible={compatible}, expected={expected_workers}; last response: {last}"
    )


def sample_nodes(names: list[str]) -> dict[str, Any]:
    return {name: scale.sample_container_cgroup(name) for name in names}


def evict_volume_page_cache(volume: str, *, image: str = PAGE_CACHE_HELPER_IMAGE) -> dict[str, Any]:
    """Evict this benchmark volume's Linux guest file pages and verify residency."""
    helper = HERE / "page_cache_control.py"
    command = [
        "docker", "run", "--rm",
        "--mount", f"type=volume,source={volume},target=/data,readonly",
        "--mount", f"type=bind,source={helper.resolve()},target=/page_cache_control.py,readonly",
        image, "python", "/page_cache_control.py", "evict", "/data",
    ]
    output = subprocess.check_output(command, text=True, stderr=subprocess.STDOUT)
    try:
        result = json.loads(output.strip().splitlines()[-1])
    except (IndexError, json.JSONDecodeError) as error:
        raise RuntimeError(f"Invalid page-cache helper response: {output!r}") from error
    if result.get("files", 0) < 1 or result.get("bytes", 0) < 1:
        raise RuntimeError(f"Page-cache helper did not find benchmark data: {result}")
    residual = result.get("resident_after_fraction")
    if not isinstance(residual, (int, float)) or residual > 0.01:
        raise RuntimeError(
            "Could not establish a cold file-cache state for the isolated benchmark volume: "
            f"resident_after_fraction={residual!r}, result={result}"
        )
    return result


def aggregate_delta(before: dict[str, Any], after: dict[str, Any]) -> dict[str, Any]:
    node_deltas = {
        name: scale.resource_delta(before[name], after[name], 1)
        for name in before
    }
    cpu = [d["cpu_usage_seconds"] for d in node_deltas.values() if d["cpu_usage_seconds"] is not None]
    spans = [d["sample_span_seconds"] for d in node_deltas.values() if d["cpu_usage_seconds"] is not None]
    current = [d["memory_after_bytes"] for d in node_deltas.values() if d["memory_after_bytes"] is not None]
    peak = [d["memory_peak_bytes"] for d in node_deltas.values() if d["memory_peak_bytes"] is not None]
    return {
        "sampling_method": "per-container cgroup counters sampled around the query; Docker sampling runs outside the query timer",
        "cpu_usage_seconds_total": sum(cpu) if len(cpu) == len(before) else None,
        "sample_span_seconds_min": min(spans) if spans else None,
        "average_cpu_cores_used_cluster": sum(cpu) / min(spans) if cpu and spans and min(spans) > 0 else None,
        "memory_after_bytes_total": sum(current) if len(current) == len(before) else None,
        "sum_container_memory_high_water_bytes": sum(peak) if len(peak) == len(before) else None,
        "per_node": node_deltas,
        "limitations": sorted({e for d in node_deltas.values() for e in d.get("counter_errors", [])}),
        "counter_limitations": sorted({e for d in node_deltas.values() for e in d.get("counter_limitations", [])}),
    }


def percentile(values: list[float], fraction: float) -> float | None:
    if not values:
        return None
    ordered = sorted(values)
    return ordered[max(0, math.ceil(fraction * len(ordered)) - 1)]


def runtime_snapshot(names: list[str]) -> dict[str, Any]:
    """Record only lifecycle fields. Docker inspect also contains credentials."""
    nodes = docker_json("inspect", *names)
    result = {}
    for name, node in zip(names, nodes, strict=True):
        state = node["State"]
        result[name] = {
            "id": node["Id"], "started_at": state["StartedAt"],
            "restart_count": node["RestartCount"], "status": state["Status"],
            "oom_killed": state["OOMKilled"],
        }
    return result


def check_runtime(report: dict[str, Any], names: list[str]) -> None:
    current = runtime_snapshot(names)
    evidence = report.setdefault("runtime_continuity", {"initial": current})
    evidence["latest"] = current
    changed = [
        name for name, node in current.items()
        if node["status"] != "running" or node["oom_killed"] or node != evidence["initial"].get(name)
    ]
    if changed:
        raise RuntimeError(f"Containers stopped, restarted or replaced during qualification: {changed}")


def pooled_load_metrics(batches: list[dict[str, Any]]) -> dict[str, Any]:
    """Weight each request equally for tail latency and include release time in throughput."""
    requested = sum(batch["requests"] for batch in batches)
    exact = sum(batch["successful_exact_requests"] for batch in batches)
    wall_ms = sum(batch["batch_wall_ms_including_result_release"] for batch in batches)
    latencies = [ms for batch in batches for ms in batch["request_latency_ms"]]
    return {
        "requests": requested,
        "exact_requests": exact,
        "failed_or_mismatched": requested - exact,
        "end_to_end_exact_qps": exact * 1000 / wall_ms if wall_ms else None,
        "p95_ms": percentile(latencies, .95) if len(latencies) == exact == requested else None,
        "p99_ms": percentile(latencies, .99) if len(latencies) == exact == requested else None,
    }


def mixed_workload_assignment(query_ids: list[str], clients: int, repetition: int) -> list[str]:
    """Assign the same deterministic, rotated query mix to each engine round."""
    if not query_ids:
        raise ValueError("mixed workload requires at least one query ID")
    if clients < 1 or repetition < 0:
        raise ValueError("clients must be positive and repetition must be non-negative")
    offset = repetition % len(query_ids)
    rotated = query_ids[offset:] + query_ids[:offset]
    return [rotated[index % len(rotated)] for index in range(clients)]


def execution_path_is_qualified(
    telemetry: dict[str, Any], *, metadata_count_fast_path: bool, allow_context_result: bool
) -> bool:
    """Keep precomputed context answers distinct from distributed SQL work."""
    if metadata_count_fast_path:
        return True
    if telemetry.get("execution_mode") == "context":
        return allow_context_result
    return bool(
        telemetry.get("execution_mode") == "distributed"
        and telemetry.get("stage_count")
        and telemetry.get("task_count")
    )


def run(args: argparse.Namespace) -> dict[str, Any]:
    import trino

    delta_root = args.delta_table.resolve(strict=True)
    source_root = args.data_root.resolve(strict=True)
    if not delta_root.is_relative_to(source_root):
        raise ValueError(f"Delta table must be under --data-root: {source_root}")
    snapshot = scale.delta_snapshot(delta_root, args.delta_version)
    if snapshot["version"] != snapshot["latest_version"] or snapshot["active_rows_from_footers"] != scale.TARGET_ROWS:
        raise ValueError("Expected the latest active Delta snapshot with exactly 504,000,000 rows")
    columns = scale.read_schema(delta_root, snapshot)
    if args.capacity == 2 and not (args.trino_data_docker_volume and args.engine_data_docker_volume):
        raise ValueError("Double capacity requires both named-volume flags for isolated, matched limits")
    cpu_limit = args.capacity * scale.CPU_LIMIT
    memory_limit = args.capacity * scale.MEMORY_LIMIT
    nodes = node_shape(args.worker_count, args.coordinator_cpu, args.coordinator_memory_gib, args.capacity)
    query_specs = fixture_query_specs()
    if args.query_id not in query_specs:
        raise ValueError(f"Unknown scale-suite query ID: {args.query_id}")
    if args.cold_repetitions and not (args.engine_data_docker_volume and args.trino_data_docker_volume):
        raise ValueError("Verified cold samples require both --engine-data-docker-volume and --trino-data-docker-volume")
    base_query = query_specs[args.query_id]["sql"]
    mixed_query_ids = list(dict.fromkeys(args.mixed_concurrency_query_ids or []))
    unknown_mixed = sorted(set(mixed_query_ids) - set(query_specs))
    if unknown_mixed:
        raise ValueError(f"Unknown mixed-concurrency query IDs: {', '.join(unknown_mixed)}")
    if mixed_query_ids and args.concurrency < 2:
        raise ValueError("--mixed-concurrency-query-ids requires --concurrency of at least 2")

    run_id = secrets.token_hex(6)
    schema_name = "dist504m_" + run_id
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=True)
    stage_parent = (scale.ROOT / "tmp/qualification-lake" / schema_name).resolve()
    staged = stage_parent / "events"
    stage_info = scale.stage_hardlinks(delta_root, snapshot, staged)
    image_info = docker_json("image", "inspect", args.docker_image)[0]
    trino_info = docker_json("inspect", scale.TRINO_CONTAINER)[0]
    trino_host_data_mount = None
    if not args.trino_data_docker_volume:
        try:
            trino_host_data_mount = validate_existing_trino_lake_mount(
                trino_info, scale.ROOT / "tmp/qualification-lake",
            )
        except RuntimeError:
            shutil.rmtree(stage_parent, ignore_errors=True)
            raise
    # The existing container supplies the pinned image. Only the ephemeral
    # reference receives a different capacity and is inspected separately.
    template_limits = {"NanoCpus": scale.CPU_LIMIT * 1_000_000_000, "Memory": scale.MEMORY_LIMIT}
    wanted_trino_limits = {"NanoCpus": cpu_limit * 1_000_000_000, "Memory": memory_limit}
    actual_trino_limits = {"NanoCpus": trino_info["HostConfig"].get("NanoCpus"), "Memory": trino_info["HostConfig"].get("Memory")}
    if not trino_info["State"]["Running"] or actual_trino_limits != template_limits:
        shutil.rmtree(stage_parent, ignore_errors=True)
        raise RuntimeError(f"Trino reference must be running at 4 CPU/8 GiB; found {actual_trino_limits}")

    network = "kaveon-dist504m-" + run_id
    names = [f"{network}-{i}" for i in range(len(nodes))]
    ports = [scale.free_port() for _ in names]
    base = f"http://127.0.0.1:{ports[0]}"
    trino_container = (
        f"kaveon-dist504m-trino-{run_id}"
        if args.trino_data_docker_volume else scale.TRINO_CONTAINER
    )
    trino_port = scale.free_port() if args.trino_data_docker_volume else scale.TRINO_PORT
    trino_base = f"http://127.0.0.1:{trino_port}"
    image_id = image_info["Id"]
    trino_connection = None
    created_network = False
    created_trino_schema = False
    created_nodes: list[str] = []
    use_data_volume = args.engine_data_docker_volume or args.trino_data_docker_volume
    data_volume = f"kaveon-dist504m-data-{run_id}" if use_data_volume else None
    created_data_volume = False
    created_trino = False
    report: dict[str, Any] = {
        "run_id": run_id,
        "state": "starting",
        "started_at_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "scope": "Local 504M-row query correctness and matched-resource comparison; each Engine execution path is reported explicitly. Not cloud evidence or an engine-wide claim.",
        "context_result_opt_in": args.allow_context_result,
        "source": {
            "git_head": subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=scale.ROOT, text=True).strip(),
            "dirty_worktree": bool(subprocess.check_output(["git", "status", "--porcelain"], cwd=scale.ROOT, text=True).strip()),
            "runner_sha256": scale.sha256_bytes(Path(__file__).read_bytes()),
        },
        "data_snapshot": {k: v for k, v in snapshot.items() if k != "files"},
        "input": {"table": str(delta_root), "schema": columns, "trino_hardlink_staging": stage_info},
        "storage_comparison": {
            "engine_data_mode": "docker_named_volume" if args.engine_data_docker_volume else "windows_host_bind_mount",
            "trino_data_mode": "docker_named_volume" if args.trino_data_docker_volume else "existing_host_bind_mount",
            "same_payload_manifest": True,
            "same_storage_path_and_cache": (
                bool(args.engine_data_docker_volume and args.trino_data_docker_volume)
                or not bool(data_volume)
            ),
            "latency_comparison_eligible": (
                bool(args.engine_data_docker_volume and args.trino_data_docker_volume)
                or not bool(data_volume)
            ),
            "note": (
                "Both engines read the same temporary Docker named volume and file set."
                if args.engine_data_docker_volume and args.trino_data_docker_volume else
                "Diagnostic only: Engine and Trino use different storage mounts; exact results remain comparable, elapsed times do not."
                if data_volume else "Both engines read the same staged host files; host page-cache state remains uncontrolled."
            ),
            "trino_existing_host_mount": trino_host_data_mount,
        },
        "images": {"kaveon": args.docker_image, "kaveon_image_id": image_id, "trino_image_id": trino_info["Image"], "trino_version": None},
        "resources": {"kaveon_total_cpu": cpu_limit, "kaveon_total_memory_bytes": memory_limit, "kaveon_node_split": nodes,
                      "trino_nodes": 1, "trino_cpu": cpu_limit, "trino_memory_bytes": memory_limit,
                      "fair_total_resource_comparison": True},
        "cache": (
            f"Engine result cache disabled. One initial run, {args.warmups} warmup runs, "
            f"and {args.repetitions} measured runs per engine. Host page-cache state is uncontrolled."
            + (" Separate samples evict and verify Linux guest page-cache residency for this run's isolated shared Docker volume; backing host/storage caches may remain warm." if args.cold_repetitions else "")
        ),
        "warmups": args.warmups,
        "repetitions": args.repetitions,
        "cold_repetitions": args.cold_repetitions,
        "cold_page_cache": {
            "enabled": bool(args.cold_repetitions),
            "scope": "per-file POSIX_FADV_DONTNEED on this isolated read-only named volume; guest page cache only, no global cache flush",
            "backing_cache_note": "Docker Desktop host, filesystem, and storage-device caches are outside mincore visibility and may remain warm.",
            "helper_image": PAGE_CACHE_HELPER_IMAGE,
            "helper_script_sha256": scale.sha256_bytes((HERE / "page_cache_control.py").read_bytes()),
            "residency_threshold_fraction": 0.01,
            "samples": {"kaveon": [], "trino": []},
        },
        "exchange_compression": args.exchange_compression,
        "scan_configuration": {
            "local_parallelism_requested": args.local_parallelism,
            "local_parallelism_per_node": (
                None if args.local_parallelism == "auto" else int(args.local_parallelism)
            ),
            "local_parallelism_source": (
                "Engine runtime cgroup detection"
                if args.local_parallelism == "auto" else "qualification override"
            ),
            "scan_partitions_per_worker_override": args.scan_partitions_per_worker,
            "delta_batch_size_rows": args.delta_batch_size,
            "local_parquet_buffer_capacity_bytes": (
                None if args.adaptive_local_parquet_buffer
                else (32_768 if args.local_parquet_buffer_capacity is None
                      else args.local_parquet_buffer_capacity)
            ),
            "adaptive_local_parquet_buffer": args.adaptive_local_parquet_buffer,
            "dictionary_utf8_eq_key_fast_path": os.environ.get(
                "KAVEON_DICTIONARY_UTF8_EQ_KEY_FAST_PATH", "true"
            ).strip().lower() not in {"0", "false", "off", "no"},
            "late_materialisation": args.late_materialisation,
            "local_parquet_mmap_enabled": args.local_parquet_mmap,
            "projected_readahead_requested": args.projected_readahead,
            "local_delta_parallel_readers": args.local_delta_parallel_readers,
            # Direct-reader partial aggregation is a coordinator-local
            # execution option. This runner always constructs distributed
            # worker fragments, whose PartialAggregate operator does not
            # consult that setting.
            "local_delta_parallel_aggregation": False,
            "local_delta_parallel_aggregation_scope": (
                "coordinator-local only; not applied by the distributed fragment runner"
            ),
            "query_memory_limit_fraction_of_node": args.query_memory_limit_fraction,
            "utf8_view_enabled": args.use_utf8_view,
            "partial_round_robin_enabled": args.partial_round_robin,
            "scan_cpu_timing_enabled": args.scan_cpu_timing,
            "parquet_range_diagnostics_enabled": args.parquet_range_diagnostics,
        },
        "cluster": {},
        "queries": [],
        "local_only": True,
    }
    report_path = output / "report.json"

    def save(state: str) -> None:
        report["state"] = state
        report["updated_at_utc"] = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
        scale.atomic_write_json(report_path, report)

    save("starting")
    try:
        if data_volume:
            subprocess.check_call(["docker", "volume", "create", "--label", "kaveon.qualification=distributed-504m", data_volume], stdout=subprocess.DEVNULL)
            created_data_volume = True
            copy_command = [
                "docker", "run", "--rm",
                "--mount", f"type=bind,source={stage_parent},target=/source,readonly",
                "--mount", f"type=volume,source={data_volume},target=/data",
                "node:22-alpine", "sh", "-ec",
                f"mkdir -p /data/{schema_name}; cp -a /source/. /data/{schema_name}/; "
                "source_count=$(find /source -type f | wc -l); volume_count=$(find /data -type f | wc -l); "
                "test \"$source_count\" = \"$volume_count\"; printf 'copied_files=%s\\n' \"$volume_count\"",
            ]
            copy_output = subprocess.check_output(copy_command, text=True).strip()
            report["storage_comparison"]["volume_copy"] = copy_output
            if "copied_files=" not in copy_output:
                raise RuntimeError(f"Docker volume copy did not report file verification: {copy_output}")
        subprocess.check_call(["docker", "network", "create", network], stdout=subprocess.DEVNULL)
        created_network = True
        if args.trino_data_docker_volume:
            trino_mount = ["--mount", f"type=volume,source={data_volume},target=/qualification-lake,readonly"]
            catalog_file = scale.ROOT / "engine/qualification/catalog/lake.properties"
            trino_command = [
                "docker", "run", "--detach", "--name", trino_container,
                "--network", network, "--cpus", str(cpu_limit), "--memory", str(memory_limit),
                "-p", f"127.0.0.1:{trino_port}:8080",
                *trino_mount,
                "--mount", f"type=bind,source={catalog_file},target=/etc/trino/catalog/lake.properties,readonly",
                trino_info["Image"],
            ]
            subprocess.check_call(trino_command, stdout=subprocess.DEVNULL)
            created_trino = True
            trino_runtime = docker_json("inspect", trino_container)[0]
            trino_limits = {
                "NanoCpus": trino_runtime["HostConfig"].get("NanoCpus"),
                "Memory": trino_runtime["HostConfig"].get("Memory"),
            }
            trino_volume_mount = next(
                (mount for mount in trino_runtime.get("Mounts", [])
                 if mount.get("Destination") == "/qualification-lake"),
                None,
            )
            if trino_runtime.get("Image") != trino_info["Image"] or trino_limits != wanted_trino_limits:
                raise RuntimeError(f"Isolated Trino image/resource mismatch: {trino_runtime.get('Image')} {trino_limits}")
            if not trino_volume_mount or trino_volume_mount.get("Name") != data_volume or trino_volume_mount.get("RW") is not False:
                raise RuntimeError(f"Isolated Trino did not mount the shared read-only data volume: {trino_volume_mount}")
            report["storage_comparison"]["trino_runtime"] = {
                "image_id": trino_runtime.get("Image"),
                "resource_limits": trino_limits,
                "data_mount": {key: trino_volume_mount.get(key) for key in ("Type", "Name", "Destination", "RW")},
            }
            deadline = time.monotonic() + 120
            last_trino_error: Any = None
            while time.monotonic() < deadline:
                state = subprocess.run(
                    ["docker", "inspect", "-f", "{{.State.Running}}", trino_container],
                    capture_output=True, text=True,
                )
                if state.returncode or state.stdout.strip() != "true":
                    logs = subprocess.run(["docker", "logs", "--tail", "80", trino_container], capture_output=True, text=True)
                    raise RuntimeError(f"Isolated Trino stopped before readiness:\n{logs.stdout}\n{logs.stderr}")
                try:
                    response = requests.get(f"{trino_base}/v1/info", timeout=3)
                    response.raise_for_status()
                    break
                except requests.RequestException as error:
                    last_trino_error = str(error)
                time.sleep(0.5)
            else:
                raise TimeoutError(f"Isolated Trino did not become ready: {last_trino_error}")
        exchange_token = secrets.token_urlsafe(32)
        for index, (name, node, host_port) in enumerate(zip(names, nodes, ports)):
            coordinator = index == 0
            env = {
                "KAVEON_NODE_ID": f"dist504m-{run_id}-{index}",
                "KAVEON_ENVIRONMENT": "qualification",
                "KAVEON_COORDINATOR": str(coordinator).lower(),
                "KAVEON_HTTP_PORT": "8080",
                "KAVEON_BIND_HOST": "0.0.0.0",
                "KAVEON_INSECURE_DEVELOPMENT": "true",
                "KAVEON_DATA_DIR": "/data",
                "KAVEON_ADVERTISED_URI": f"http://{name}:8080",
                "KAVEON_DISCOVERY_URI": f"http://{names[0]}:8080",
                "KAVEON_TRINO_PUBLIC_ORIGIN": base,
                "KAVEON_CATALOG_DIR": "/tmp/catalogs",
                "KAVEON_CATALOG_DATABASE_PATH": "/tmp/catalog.db",
                "KAVEON_EXCHANGE_TOKEN": exchange_token,
                "KAVEON_PARTIAL_ROUND_ROBIN": "1" if args.partial_round_robin else "0",
                "KAVEON_LOCAL_DELTA_PARALLEL_READERS": str(args.local_delta_parallel_readers),
                "KAVEON_LOCAL_PARQUET_BUFFER_CAPACITY": (
                    "auto" if args.adaptive_local_parquet_buffer
                    else str(32_768 if args.local_parquet_buffer_capacity is None
                             else args.local_parquet_buffer_capacity)
                ),
                "KAVEON_DICTIONARY_UTF8_EQ_KEY_FAST_PATH": os.environ.get(
                    "KAVEON_DICTIONARY_UTF8_EQ_KEY_FAST_PATH", "true"
                ).strip().lower(),
                "KAVEON_LATE_MATERIALISATION": args.late_materialisation,
                "KAVEON_DELTA_BATCH_SIZE": str(args.delta_batch_size),
                "KAVEON_QUERY_MEMORY_LIMIT_BYTES": str(int(node["memory_bytes"] * args.query_memory_limit_fraction)),
                "KAVEON_MEMORY_ADMISSION_LIMIT_BYTES": str(int(node["memory_bytes"] * 0.82)),
            }
            env["KAVEON_EXCHANGE_COMPRESSION"] = args.exchange_compression
            if args.local_parallelism != "auto":
                env["KAVEON_LOCAL_PARALLELISM"] = str(args.local_parallelism)
            if args.scan_partitions_per_worker is not None:
                env["KAVEON_SCAN_PARTITIONS_PER_WORKER"] = str(args.scan_partitions_per_worker)
            if args.use_utf8_view:
                env["KAVEON_USE_UTF8_VIEW"] = "1"
            if args.scan_cpu_timing:
                env["KAVEON_SCAN_CPU_TIMING"] = "1"
            if args.parquet_range_diagnostics:
                env["KAVEON_PARQUET_RANGE_DIAGNOSTICS"] = "1"
            if args.projected_readahead:
                env["KAVEON_LOCAL_PARQUET_READAHEAD"] = "1"
            if args.local_parquet_mmap:
                env["KAVEON_LOCAL_PARQUET_MMAP"] = "1"
            data_mount = (
                ["--mount", f"type=volume,source={data_volume},target=/data,readonly"]
                if data_volume else
                ["--mount", f"type=bind,source={stage_parent},target=/data,readonly"]
            )
            command = ["docker", "run", "--detach", "--name", name, "--network", network,
                       "--cpus", str(node["cpus"]), "--memory", str(node["memory_bytes"]),
                       "-p", f"127.0.0.1:{host_port}:8080", *data_mount]
            command.extend([arg for key, value in env.items() for arg in ("-e", f"{key}={value}")])
            command.append(args.docker_image)
            subprocess.check_call(command, stdout=subprocess.DEVNULL)
            created_nodes.append(name)
        cluster = wait_cluster(base, names, args.worker_count)
        report["cluster"] = {"registration_response": cluster, "node_names": names}
        inspected = [docker_json("inspect", name)[0] for name in names]
        actual_nodes = []
        for node, item in zip(nodes, inspected):
            limits = {"NanoCpus": item["HostConfig"].get("NanoCpus"), "Memory": item["HostConfig"].get("Memory")}
            expected = {"NanoCpus": int(node["cpus"] * 1_000_000_000), "Memory": node["memory_bytes"]}
            if item["Image"] != image_id or limits != expected:
                raise RuntimeError(f"Engine node {item['Name']} image/resource mismatch: {item['Image']} {limits} expected {expected}")
            data_mount = next(
                (mount for mount in item.get("Mounts", []) if mount.get("Destination") == "/data"),
                None,
            )
            if args.engine_data_docker_volume and (
                not data_mount or data_mount.get("Name") != data_volume or data_mount.get("RW") is not False
            ):
                raise RuntimeError(f"Engine node {item['Name']} did not mount the shared read-only data volume: {data_mount}")
            scan_override = next(
                (value.split("=", 1)[1] for value in item["Config"].get("Env", [])
                 if value.startswith("KAVEON_SCAN_PARTITIONS_PER_WORKER=")),
                None,
            )
            compression = [value.split("=", 1)[1] for value in item["Config"].get("Env", [])
                           if value.startswith("KAVEON_EXCHANGE_COMPRESSION=")]
            if compression != [args.exchange_compression]:
                raise RuntimeError(f"Unexpected exchange compression on {item['Name']}")
            actual_nodes.append({"name": item["Name"].lstrip("/"), "image_id": item["Image"],
                                 "exchange_compression_env": compression[0],
                                 "limits": limits, "scan_partitions_per_worker_env": scan_override})
        report["cluster"]["inspected_nodes"] = actual_nodes
        monitored = [*names, trino_container]
        check_runtime(report, monitored)

        with requests.Session() as session:
            engine_table_location = f"{schema_name}/events" if args.engine_data_docker_volume else "events"
            for ddl in (
                "CREATE CATALOG IF NOT EXISTS Kaveon WITH (storage = 'local', base_path = '/data')",
                "CREATE SCHEMA IF NOT EXISTS Kaveon.usage",
                f"CREATE TABLE IF NOT EXISTS Kaveon.usage.kaveon_events_enriched WITH (location = '{engine_table_location}', format = 'delta')",
            ):
                scale.kaveon_execute(session, base, {}, ddl)

        cluster = wait_catalog_compatible_workers(base, args.worker_count)
        report["cluster"]["post_ddl_snapshot_barrier"] = cluster
        save("running")

        trino_connection = trino.dbapi.connect(host="127.0.0.1", port=trino_port, user="qualification",
                                               catalog="lake", schema="default", request_timeout=300)
        cursor = trino_connection.cursor()
        trino_version = cursor.execute("SELECT version()").fetchone()[0]
        active_nodes = cursor.execute("SELECT COUNT(*) FROM system.runtime.nodes WHERE state = 'active'").fetchone()[0]
        if active_nodes != 1:
            raise RuntimeError(f"Expected one Trino node, found {active_nodes}")
        report["images"]["trino_version"] = trino_version
        report["trino_active_nodes"] = active_nodes
        columns_sql = ", ".join(f'"{c["name"]}" {c["sql_type"]}' for c in columns)
        cursor.execute(f"CREATE SCHEMA lake.{schema_name}").fetchall()
        created_trino_schema = True
        trino_table_location = f"local:///qualification-lake/{schema_name}/events"
        cursor.execute(f"CREATE TABLE lake.{schema_name}.events ({columns_sql}) WITH (format='PARQUET', external_location='{trino_table_location}')").fetchall()
        trino_sql = base_query.replace(scale.TABLE_REF, f"lake.{schema_name}.events")
        kaveon_sql = base_query.replace(scale.TABLE_REF, "Kaveon.usage.kaveon_events_enriched")

        def measured(engine: str, *, capture_telemetry: bool = False):
            node_names = names if engine == "kaveon" else [trino_container]
            before = sample_nodes(node_names)
            result = scale.execute_protocol_query(
                host="127.0.0.1", port=ports[0] if engine == "kaveon" else trino_port,
                catalog="Kaveon" if engine == "kaveon" else "lake",
                schema="usage" if engine == "kaveon" else schema_name,
                sql=kaveon_sql if engine == "kaveon" else trino_sql,
                kaveon_base=base if engine == "kaveon" else None,
                capture_telemetry=(engine == "kaveon" and capture_telemetry),
            )
            after = sample_nodes(node_names)
            resources = aggregate_delta(before, after) if engine == "kaveon" else scale.resource_delta(before[trino_container], after[trino_container], cpu_limit)
            return result, resources

        for phase, phase_repetitions in (("initial", 1), ("warmup", args.warmups), ("measured", args.repetitions)):
            for repetition in range(phase_repetitions):
                order = ["trino", "kaveon"] if repetition % 2 == 0 else ["kaveon", "trino"]
                outputs = {}
                for engine in order:
                    result, resources = measured(engine, capture_telemetry=(phase == "initial"))
                    outputs[engine] = result
                    record = {"phase": phase, "repetition": repetition + 1, "elapsed_ms": result[2], "resources": resources}
                    if engine == "kaveon" and result[3]:
                        record["telemetry"] = result[3]
                    elif engine == "trino" and result[3]:
                        record["telemetry"] = result[3]
                    report.setdefault("samples", {}).setdefault(engine, []).append(record)
                if outputs["kaveon"][0] != outputs["trino"][0] or outputs["kaveon"][1] != outputs["trino"][1]:
                    raise RuntimeError(f"Exact result or schema mismatch in {phase} run {repetition + 1}")
            save("running")

        for repetition in range(args.cold_repetitions):
            order = ["trino", "kaveon"] if repetition % 2 == 0 else ["kaveon", "trino"]
            outputs = {}
            for engine in order:
                eviction = evict_volume_page_cache(data_volume)
                result, resources = measured(engine, capture_telemetry=False)
                outputs[engine] = result
                report["cold_page_cache"]["samples"][engine].append({
                    "repetition": repetition + 1,
                    "elapsed_ms": result[2],
                    "resources": resources,
                    "telemetry": result[3],
                    "eviction": eviction,
                    "exact_result_and_schema": None,
                })
            exact = outputs["kaveon"][0] == outputs["trino"][0] and outputs["kaveon"][1] == outputs["trino"][1]
            for engine in ("kaveon", "trino"):
                report["cold_page_cache"]["samples"][engine][-1]["exact_result_and_schema"] = exact
            if not exact:
                raise RuntimeError(f"Cold sample result/schema mismatch in repetition {repetition + 1}")
            save("running")
        if args.cold_repetitions:
            cold_k = [sample["elapsed_ms"] for sample in report["cold_page_cache"]["samples"]["kaveon"]]
            cold_t = [sample["elapsed_ms"] for sample in report["cold_page_cache"]["samples"]["trino"]]
            report["cold_page_cache"]["median_ms"] = {
                "kaveon": statistics.median(cold_k),
                "trino": statistics.median(cold_t),
                "kaveon_over_trino": statistics.median(cold_k) / statistics.median(cold_t),
            }

        k_values = [r["elapsed_ms"] for r in report["samples"]["kaveon"] if r["phase"] == "measured"]
        t_values = [r["elapsed_ms"] for r in report["samples"]["trino"] if r["phase"] == "measured"]
        first_k = next(r for r in report["samples"]["kaveon"] if r["phase"] == "initial")
        report["queries"] = [{
            "id": args.query_id,
            "kaveon_sql": kaveon_sql,
            "trino_sql": trino_sql,
            "exact_result_and_schema_match": True,
            "result_schema": outputs["kaveon"][0],
            "result_rows": len(outputs["kaveon"][1]),
            "rows_sha256": scale.sha256_bytes(json.dumps(outputs["kaveon"][1], sort_keys=True, default=str, separators=(",", ":")).encode()),
            "distributed_telemetry": first_k.get("telemetry"),
            "warm_samples_ms": {"kaveon": k_values, "trino": t_values},
            "warm_median_ms": {"kaveon": statistics.median(k_values), "trino": statistics.median(t_values)},
            "kaveon_over_trino": (
                statistics.median(k_values) / statistics.median(t_values)
                if report["storage_comparison"]["latency_comparison_eligible"] else None
            ),
        }]
        telemetry = first_k.get("telemetry") or {}
        totals = exchange_payload_totals(telemetry)
        report["initial_exchange_bytes"] = totals
        if args.require_balanced_exchange and (
            not totals or not totals["exchange_output_bytes"]
            or totals["exchange_input_bytes"] != totals["exchange_output_bytes"]
        ):
            raise RuntimeError(f"Expected complete, nonzero, balanced IPC byte counters: {totals}")
        metadata_count_fast_path = (
            args.query_id == "count_star"
            and telemetry.get("execution_mode") == "coordinator"
            and telemetry.get("execution_detail") == "exact count answered from table metadata"
            and telemetry.get("scan_count") == 0
            and telemetry.get("stage_count") == 0
            and telemetry.get("task_count") == 0
        )
        if metadata_count_fast_path:
            expected_rows = report["data_snapshot"].get("active_rows_from_footers")
            result_rows = outputs["kaveon"][1]
            actual_count = result_rows[0][0] if len(result_rows) == 1 and len(result_rows[0]) == 1 else None
            if expected_rows is None or actual_count is None or int(actual_count) != expected_rows:
                raise RuntimeError(
                    "Metadata-only COUNT(*) did not match the active Delta snapshot's Parquet footer count: "
                    f"result={actual_count}, expected={expected_rows}"
                )
        task_scans = [
            task["scan"]
            for task in telemetry.get("tasks", [])
            if isinstance(task, dict)
            and isinstance(task.get("scan"), dict)
            and task["scan"].get("files_opened", 0) > 0
        ]
        reader_overlap_by_task = [
            scan.get("max_concurrent_reader_calls") for scan in task_scans
        ]
        observed_reader_overlap = [
            value for value in reader_overlap_by_task if isinstance(value, int) and value > 0
        ]
        max_observed_reader_overlap = max(observed_reader_overlap, default=None)
        report["scan_configuration"]["reader_overlap_by_scan_task"] = reader_overlap_by_task
        report["scan_configuration"]["max_concurrent_reader_calls_observed"] = max_observed_reader_overlap
        report["validation"] = {
            "exact_result_equality_all_samples": True,
            "rows_per_result": len(outputs["kaveon"][1]),
            "kaveon_execution_mode": telemetry.get("execution_mode"),
            "kaveon_stage_count": telemetry.get("stage_count"),
            "kaveon_task_count": telemetry.get("task_count"),
            "active_workers": cluster.get("active_workers"),
            "local_delta_parallel_reader_cap": args.local_delta_parallel_readers,
            "local_delta_read_ahead_observed": (
                max_observed_reader_overlap >= 2
                if args.local_delta_parallel_readers > 1 and max_observed_reader_overlap is not None
                else None
            ),
            "metadata_only_count_verified_against_snapshot_footers": metadata_count_fast_path,
            "context_result_path_explicitly_allowed": bool(
                args.allow_context_result and telemetry.get("execution_mode") == "context"
            ),
        }
        if not execution_path_is_qualified(
            telemetry,
            metadata_count_fast_path=metadata_count_fast_path,
            allow_context_result=args.allow_context_result,
        ):
            raise RuntimeError(f"Query did not prove the explicitly expected execution path: {report['validation']}")
        if (
            args.local_delta_parallel_readers > 1
            and report["validation"]["local_delta_read_ahead_observed"] is False
            and not metadata_count_fast_path
        ):
            raise RuntimeError(
                "The configured Delta read-ahead was not observed in worker scan telemetry: "
                f"{report['scan_configuration']}"
            )
        if args.concurrency > 1:
            mixed_sql: dict[str, dict[str, str]] = {}
            mixed_expected: dict[str, tuple[Any, Any]] = {}
            for query_id in mixed_query_ids:
                source_sql = query_specs[query_id]["sql"]
                k_sql = source_sql.replace(scale.TABLE_REF, "Kaveon.usage.kaveon_events_enriched")
                t_sql = source_sql.replace(scale.TABLE_REF, f"lake.{schema_name}.events")
                k_result = scale.execute_protocol_query(
                    host="127.0.0.1", port=ports[0], catalog="Kaveon", schema="usage",
                    sql=k_sql, kaveon_base=base, capture_telemetry=False,
                )
                t_result = scale.execute_protocol_query(
                    host="127.0.0.1", port=trino_port, catalog="lake", schema=schema_name,
                    sql=t_sql, capture_telemetry=False,
                )
                if k_result[0] != t_result[0] or k_result[1] != t_result[1]:
                    raise RuntimeError(f"Mixed-workload baseline differs from Trino for {query_id}")
                mixed_sql[query_id] = {"kaveon": k_sql, "trino": t_sql}
                mixed_expected[query_id] = (k_result[0], k_result[1])
            expected_schema = outputs["kaveon"][0]
            expected_rows = outputs["kaveon"][1]
            concurrent = {
                "concurrency": args.concurrency,
                "repetitions": args.concurrency_repetitions,
                "workload_mode": "deterministic mixed query mix" if mixed_query_ids else "same query per client",
                "mixed_query_ids": mixed_query_ids,
                "mixed_baselines_exact_between_engines": bool(mixed_query_ids),
                "mixed_baseline_result_rows": {
                    query_id: len(mixed_expected[query_id][1]) for query_id in mixed_query_ids
                },
                "cache_note": "Runs follow serial warmups; host page-cache state is shared and uncontrolled.",
                "engine_order": "Alternates which engine runs first each round.",
                "engines": {"kaveon": [], "trino": []},
            }
            for repetition in range(args.concurrency_repetitions):
                client_queries = mixed_workload_assignment(
                    mixed_query_ids, args.concurrency, repetition
                ) if mixed_query_ids else [args.query_id] * args.concurrency
                order = ["trino", "kaveon"] if repetition % 2 == 0 else ["kaveon", "trino"]
                for engine in order:
                    node_names = names if engine == "kaveon" else [trino_container]
                    before = sample_nodes(node_names)
                    batch_started = time.perf_counter()
                    barrier = Barrier(args.concurrency)

                    def request_one(client_index: int) -> dict[str, Any]:
                        query_id = client_queries[client_index]
                        query_sql = (
                            mixed_sql[query_id][engine]
                            if mixed_query_ids
                            else (kaveon_sql if engine == "kaveon" else trino_sql)
                        )
                        expected = mixed_expected.get(query_id) if mixed_query_ids else (expected_schema, expected_rows)
                        barrier.wait(timeout=30)
                        request_started = time.perf_counter()
                        result = scale.execute_protocol_query(
                            host="127.0.0.1",
                            port=ports[0] if engine == "kaveon" else trino_port,
                            catalog="Kaveon" if engine == "kaveon" else "lake",
                            schema="usage" if engine == "kaveon" else schema_name,
                            sql=query_sql,
                            kaveon_base=base if engine == "kaveon" else None,
                            capture_telemetry=False,
                        )
                        return {
                            "response_ready_ms": (request_started - batch_started) * 1000 + result[2],
                            "elapsed_ms": result[2],
                            "release_ms": result[4],
                            "query_id": query_id,
                            "exact_result_and_schema": result[0] == expected[0] and result[1] == expected[1],
                        }

                    outcomes: list[dict[str, Any]] = []
                    with ThreadPoolExecutor(max_workers=args.concurrency) as executor:
                        futures = [executor.submit(request_one, index) for index in range(args.concurrency)]
                        for future in futures:
                            try:
                                outcomes.append(future.result())
                            except Exception as error:
                                outcomes.append({"error": f"{type(error).__name__}: {error}", "exact_result_and_schema": False})
                    batch_wall_ms = (time.perf_counter() - batch_started) * 1000
                    after = sample_nodes(node_names)
                    resources = aggregate_delta(before, after) if engine == "kaveon" else scale.resource_delta(
                        before[trino_container], after[trino_container], cpu_limit
                    )
                    ready = [item["response_ready_ms"] for item in outcomes if "response_ready_ms" in item]
                    latencies = [item["elapsed_ms"] for item in outcomes if "elapsed_ms" in item]
                    successes = sum(item.get("exact_result_and_schema") is True for item in outcomes)
                    ready_span_ms = max(ready, default=None)
                    concurrent["engines"][engine].append({
                        "repetition": repetition + 1,
                        "requests": args.concurrency,
                        "workload_query_ids": client_queries,
                        "successful_exact_requests": successes,
                        "failures": [item["error"] for item in outcomes if "error" in item],
                        "exact_result_and_schema_all": successes == args.concurrency,
                        "request_latency_ms": latencies,
                        "p50_latency_ms": statistics.median(latencies) if latencies else None,
                        "p95_latency_ms": percentile(latencies, 0.95),
                        "all_responses_ready_ms": ready_span_ms,
                        "response_throughput_qps": successes * 1000 / ready_span_ms if ready_span_ms else None,
                        "batch_wall_ms_including_result_release": batch_wall_ms,
                        "end_to_end_batch_qps_including_result_release": successes * 1000 / batch_wall_ms if batch_wall_ms else None,
                        "resource_usage": resources,
                    })
                    # Preserve completed concurrency rounds if a later round fails.
                    report["concurrency_qualification"] = concurrent
                    check_runtime(report, monitored)
                    save("running")
            concurrent["pooled"] = {
                engine: pooled_load_metrics(batches) for engine, batches in concurrent["engines"].items()
            }
            ratios = {}
            for metric in ("response_throughput_qps", "p95_latency_ms"):
                values = {
                    engine: [item[metric] for item in concurrent["engines"][engine] if item.get(metric) is not None]
                    for engine in ("kaveon", "trino")
                }
                medians = {engine: statistics.median(samples) if samples else None for engine, samples in values.items()}
                ratios[metric] = medians
            throughput = ratios["response_throughput_qps"]
            p95 = ratios["p95_latency_ms"]
            concurrent["median_response_throughput_ratio_kaveon_over_trino"] = (
                throughput["kaveon"] / throughput["trino"]
                if throughput["kaveon"] is not None and throughput["trino"] else None
            )
            concurrent["median_p95_latency_ratio_kaveon_over_trino"] = (
                p95["kaveon"] / p95["trino"]
                if p95["kaveon"] is not None and p95["trino"] else None
            )
            concurrent["exact_result_and_schema_all_rounds"] = all(
                item["exact_result_and_schema_all"]
                for engine_results in concurrent["engines"].values()
                for item in engine_results
            )
            concurrent["failure_count"] = sum(
                len(item["failures"])
                for engine_results in concurrent["engines"].values()
                for item in engine_results
            )
            report["concurrency_qualification"] = concurrent
            if not concurrent["exact_result_and_schema_all_rounds"] or concurrent["failure_count"]:
                raise RuntimeError(f"Concurrent query correctness or reliability failed: {concurrent}")
        if metadata_count_fast_path:
            report["conclusion"] = (
                "The pinned Delta snapshot's metadata-only COUNT(*) exactly matched both Trino and the active Parquet footer row total. "
                "This query used no distributed stages or workers; its latency comparison applies only to this exact local snapshot and query."
            )
        elif telemetry.get("execution_mode") == "context":
            report["conclusion"] = (
                "The exact result was served from precomputed Engine context; this query used no distributed stages or tasks. "
                "The paired latency comparison applies only to this local query and context state. Include context-build "
                "and refresh cost when evaluating the workload; no raw-scan or engine-wide claim follows."
            )
        elif report["storage_comparison"]["latency_comparison_eligible"]:
            report["conclusion"] = (
                "Exact distributed output and matched storage paths plus aggregate CPU/memory limits were established for this one local query. "
                "Compare medians only for this workload; no general performance claim follows."
            )
        elif data_volume:
            report["conclusion"] = (
                "Exact distributed output was established for this local query. Engine and Trino used different storage mounts, "
                "so elapsed times are diagnostic only and are not a fair performance comparison."
            )
        else:
            report["conclusion"] = "Exact distributed output and matched aggregate CPU/memory limits were established for this one local query. Compare the recorded medians only for this workload; no general performance claim follows."
        check_runtime(report, monitored)
    except BaseException as error:
        report["failure"] = {"type": type(error).__name__, "message": str(error)}
        save("failed")
        raise
    finally:
        if trino_connection:
            if created_trino_schema:
                with contextlib.suppress(Exception):
                    trino_connection.cursor().execute(f"DROP SCHEMA lake.{schema_name} CASCADE").fetchall()
            with contextlib.suppress(Exception):
                trino_connection.close()
        if created_trino:
            subprocess.run(["docker", "rm", "-f", trino_container], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=False)
        for name in created_nodes:
            subprocess.run(["docker", "rm", "-f", name], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=False)
        if created_network:
            subprocess.run(["docker", "network", "rm", network], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=False)
        if created_data_volume and data_volume:
            subprocess.run(["docker", "volume", "rm", data_volume], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=False)
        safe_root = (scale.ROOT / "tmp/qualification-lake").resolve()
        if stage_parent.parent == safe_root:
            shutil.rmtree(stage_parent, ignore_errors=True)
    report["finished_at_utc"] = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
    save("complete")
    return report


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--docker-image", required=True)
    parser.add_argument("--exchange-compression", choices=("off", "lz4"), default="off",
                        help="Set the Arrow IPC codec on every Kaveon node.")
    parser.add_argument("--require-balanced-exchange", action="store_true",
                        help="Require positive, equal IPC input/output totals for a fully consumed, single-read exchange.")
    parser.add_argument("--delta-table", type=Path, default=scale.DEFAULT_DELTA)
    parser.add_argument("--data-root", type=Path, default=scale.DEFAULT_DATA_ROOT)
    parser.add_argument("--delta-version", type=int)
    fixture_query_ids = tuple(fixture_query_specs())
    parser.add_argument(
        "--query-id",
        action="append",
        choices=fixture_query_ids,
        help="One 504M query ID (one serial query per invocation); includes count_distinct_user_id.",
    )
    parser.add_argument("--worker-count", type=int, choices=(2, 4), default=2,
                        help="Distributed qualification requires at least two workers.")
    parser.add_argument("--capacity", type=int, choices=(1, 2), default=1,
                        help="Per-engine budget multiplier. 1 = 4 CPU/8 GiB, 2 = 8 CPU/16 GiB on isolated volumes.")
    parser.add_argument("--coordinator-cpu", type=float, choices=(0.25, 0.5, 0.75, 1.0), default=1.0,
                        help="Coordinator share of the total Engine CPU budget.")
    parser.add_argument("--coordinator-memory-gib", type=float, choices=(0.5, 1.0, 2.0), default=2.0,
                        help="Coordinator share of the total Engine memory budget.")
    parser.add_argument("--local-parallelism", choices=("auto", "1", "2", "4"), default="auto",
                        help="Use the Engine's cgroup-aware default, or override aggregate threads per task for qualification.")
    parser.add_argument("--partial-round-robin", action="store_true",
                        help="Opt in to round-robin partial dispatch for safe aggregate shapes; qualification only, not a runtime default.")
    parser.add_argument("--scan-partitions-per-worker", type=int, choices=(1, 2, 4, 8, 16),
                        help="Override distributed scan fan-out; omit to use work-unit based planning.")
    parser.add_argument("--local-delta-parallel-readers", type=int, choices=(1, 2, 3, 4), default=1,
                        help="Bounded per-worker Delta file readers for exact partial aggregates.")
    parser.add_argument("--query-memory-limit-fraction", type=float, choices=(0.2, 0.25, 0.4, 0.65), default=0.65,
                        help="Per-task memory admission reservation as a fraction of each node's memory; workload cap only, not a default recommendation.")
    parser.add_argument("--delta-batch-size", type=int, choices=scale.DELTA_BATCH_SIZE_CHOICES, default=32_768,
                        help="Delta Parquet rows per batch (qualification-runner default: 32768; Engine runtime default: 8192).")
    buffer_group = parser.add_mutually_exclusive_group()
    buffer_group.add_argument("--local-parquet-buffer-capacity", type=int,
                              choices=scale.LOCAL_PARQUET_BUFFER_CAPACITY_CHOICES,
                              help="Use this fixed local Parquet read buffer size (default: 32768).")
    buffer_group.add_argument("--adaptive-local-parquet-buffer", action="store_true",
                              help="Use 8 KiB for filtered scans with narrow projections; retain 32 KiB for other scans.")
    parser.add_argument("--late-materialisation", choices=("auto", "always", "never"), default="auto",
                        help="Choose decoder-side or decoded-batch predicate filtering for controlled comparison.")
    parser.add_argument("--projected-readahead", action="store_true",
                        help="Request bounded Linux page-cache hints for projected, unfiltered file scans.")
    parser.add_argument("--local-parquet-mmap", action="store_true",
                        help="Use the Linux read-only mmap path; only for immutable local files, not a performance default.")
    parser.add_argument("--use-utf8-view", action="store_true", help="Use Arrow Utf8View for Parquet strings as a controlled grouping-key experiment.")
    parser.add_argument("--scan-cpu-timing", action="store_true",
                        help="Enable per-thread Parquet/read CPU timing for diagnostics; do not use elapsed time as a benchmark.")
    parser.add_argument("--parquet-range-diagnostics", action="store_true",
                        help="Record selected local Parquet ranges and gaps; diagnostic timing is not comparable.")
    parser.add_argument("--allow-context-result", action="store_true",
                        help="Qualify an exact precomputed context answer separately from distributed SQL; use only when context was intentionally prepared before the measured query.")
    parser.add_argument("--warmups", type=int, default=1,
                        help="Warm runs per engine after the initial run (default: 1).")
    parser.add_argument("--repetitions", type=int, default=3,
                        help="Measured paired runs per engine (default: 3).")
    parser.add_argument("--cold-repetitions", type=int, choices=(0, 1, 3, 5), default=0,
                        help="Additional cold-cache samples. Requires both named-volume flags and verified per-file eviction.")
    parser.add_argument("--concurrency", type=int, choices=(1, 2, 4), default=1,
                        help="After serial qualification, run this many simultaneous clients per engine; 1 disables the load phase.")
    parser.add_argument("--mixed-concurrency-query-ids", nargs="+", metavar="QUERY_ID",
                        help="Optional checked-in query IDs to rotate across concurrent clients, e.g. one_day sum_by_surface sum_by_pair. Each query is baseline-checked exactly against Trino before the load phase.")
    parser.add_argument("--concurrency-repetitions", type=int, default=3,
                        help="Matched concurrent batches per engine (default: 3).")
    parser.add_argument("--engine-data-docker-volume", action="store_true",
                        help="Mount the staged snapshot from a temporary Docker named volume into Engine nodes. Pair with --trino-data-docker-volume for a fair volume comparison.")
    parser.add_argument("--trino-data-docker-volume", action="store_true",
                        help="Run an isolated Trino reference container against the same temporary Docker named volume; combine with --engine-data-docker-volume for a matched Linux-volume comparison.")
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()
    if args.query_id is None:
        args.query_id = "sum_by_country"
    elif len(args.query_id) != 1:
        parser.error("--query-id may be supplied once; use --mixed-concurrency-query-ids for concurrent query mixes")
    else:
        args.query_id = args.query_id[0]
    if args.warmups < 1 or args.repetitions < 1 or args.concurrency_repetitions < 1:
        parser.error("warmups, repetitions, and concurrency repetitions must all be positive")
    if args.mixed_concurrency_query_ids and args.concurrency < 2:
        parser.error("--mixed-concurrency-query-ids requires --concurrency of at least 2")
    report = run(args)
    query = report["queries"][0]
    print(json.dumps({"report": str(args.output.resolve() / "report.json"), "validation": report["validation"],
                      "warm_median_ms": query["warm_median_ms"], "kaveon_over_trino": query["kaveon_over_trino"],
                      "cold_median_ms": report.get("cold_page_cache", {}).get("median_ms"),
                      "concurrency_qualification": report.get("concurrency_qualification")}, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
