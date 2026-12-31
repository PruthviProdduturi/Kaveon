"""Matched local 504M-row Delta/Parquet workload against Trino 483.

The runner stages the selected Delta JSON logs and hardlinks its exact active
Parquet files into an isolated temporary directory. Kaveon reads that staged
Delta table; Trino's local Hive catalog reads the same data files through an
external table. Both traverse the same host paths and data-file inodes; the
metadata path differs (Delta log vs Hive external table) and is recorded.

This is a local qualification runner. It requires the isolated qualification
Trino container from compose.yml and a release Kaveon Engine image. It never
starts, stops, or reconfigures shared Compose services or cloud resources.
"""
from __future__ import annotations

import argparse
import contextlib
from datetime import date, datetime
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import re
import secrets
import shutil
import socket
import statistics
import subprocess
import sys
import tempfile
import time
from typing import Any


ROOT = Path(__file__).resolve().parents[2]
DEFAULT_DELTA = ROOT / "data/adls-mirror/opensource/kaveon/kaveon_product/kaveon_events_enriched_typed"
DEFAULT_DATA_ROOT = ROOT / "data/adls-mirror/opensource"
DEFAULT_FIXTURE = Path(__file__).parent / "fixtures/scale-suite.json"
TRINO_CONTAINER = "kaveon-qualification-trino-1"
TRINO_PORT = 18080
CPU_LIMIT = 4
MEMORY_LIMIT = 8 * 1024**3
TARGET_ROWS = 504_000_000
TABLE_REF = "usage.kaveon_events_enriched"
DEFAULT_QUERY_IDS = [
    "count_star", "sum_1col", "surface_chat_sum", "one_day",
    "sum_by_surface", "sum_by_country", "sum_by_pair", "Y02", "F03", "C03",
    "count_distinct_user_id",
]
DELTA_BATCH_SIZE_CHOICES = (8_192, 16_384, 32_768, 65_536)
LOCAL_PARQUET_BUFFER_CAPACITY_CHOICES = (0, 512, 1_024, 8_192, 16_384, 24_576, 32_768, 65_536)
DEFAULT_LOCAL_PARQUET_BUFFER_CAPACITY = 32_768
MAX_LOCAL_DELTA_READERS = 4


def local_parquet_buffer_capacity(value: int) -> int:
    if value not in LOCAL_PARQUET_BUFFER_CAPACITY_CHOICES:
        allowed = ", ".join(str(capacity) for capacity in LOCAL_PARQUET_BUFFER_CAPACITY_CHOICES)
        raise ValueError(f"local Parquet buffer capacity must be one of: {allowed}")
    return value


def atomic_write_json(path: Path, document: dict[str, Any]) -> None:
    """Durably replace a progress snapshot without exposing partial JSON."""
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, temporary_name = tempfile.mkstemp(prefix=f".{path.name}.", suffix=".tmp", dir=path.parent)
    temporary = Path(temporary_name)
    try:
        with os.fdopen(fd, "w", encoding="utf-8", newline="\n") as stream:
            json.dump(document, stream, indent=2, default=str)
            stream.write("\n")
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(temporary, path)
    finally:
        with contextlib.suppress(FileNotFoundError):
            temporary.unlink()


def parse_cgroup_snapshot(output: str) -> dict[str, int | float | None]:
    """Parse the supported Linux cgroup v1/v2 CPU and memory counters."""
    values: dict[str, int | float | None] = {
        "cpu_usage_seconds": None,
        "memory_current_bytes": None,
        "memory_peak_bytes": None,
    }
    current_file = None
    for line in output.splitlines():
        if line.startswith("@@FILE@@"):
            current_file = line[len("@@FILE@@"):]
            continue
        parts = line.split()
        if not parts:
            continue
        try:
            if current_file and current_file.endswith("cpu.stat") and len(parts) == 2:
                if parts[0] == "usage_usec":
                    values["cpu_usage_seconds"] = int(parts[1]) / 1_000_000
                elif parts[0] == "usage_nsec":
                    values["cpu_usage_seconds"] = int(parts[1]) / 1_000_000_000
            elif current_file and current_file.endswith("cpuacct.usage"):
                values["cpu_usage_seconds"] = int(parts[0]) / 1_000_000_000
            elif current_file and current_file.endswith(("memory.current", "memory.usage_in_bytes")):
                values["memory_current_bytes"] = int(parts[0])
            elif current_file and current_file.endswith(("memory.peak", "memory.max_usage_in_bytes")):
                values["memory_peak_bytes"] = int(parts[0])
        except ValueError:
            continue
    return values


def resource_delta(before: dict[str, Any], after: dict[str, Any], cpu_limit: int) -> dict[str, Any]:
    """Summarize cgroup counters sampled around (but outside) one SQL timer."""
    span = max(0.0, float(after.get("sampled_at_monotonic", 0)) - float(before.get("sampled_at_monotonic", 0)))
    cpu_before = before.get("cpu_usage_seconds")
    cpu_after = after.get("cpu_usage_seconds")
    cpu_seconds = None
    cores = None
    cpu_percent = None
    if cpu_before is not None and cpu_after is not None and cpu_after >= cpu_before:
        cpu_seconds = cpu_after - cpu_before
        if span > 0:
            cores = cpu_seconds / span
            cpu_percent = 100 * cores / cpu_limit
    peak_before = before.get("memory_peak_bytes")
    peak_after = after.get("memory_peak_bytes")
    return {
        "sampling_method": "cgroup counters read immediately before and after the timed query; sampling calls are excluded from query timing",
        "sample_span_seconds": span,
        "cpu_usage_seconds": cpu_seconds,
        "average_cpu_cores_used": cores,
        "cpu_percent_of_container_limit": cpu_percent,
        "memory_after_bytes": after.get("memory_current_bytes"),
        "memory_peak_bytes": peak_after,
        "new_peak_bytes_during_interval": max(0, peak_after - peak_before) if peak_before is not None and peak_after is not None else None,
        "counter_errors": [v for v in (before.get("error"), after.get("error")) if v],
        "counter_limitations": [
            name for name, available in (
                ("cpu usage counter unavailable or reset", cpu_seconds is None),
                ("memory current counter unavailable", after.get("memory_current_bytes") is None),
                ("cgroup high-water memory counter unavailable", peak_after is None),
            ) if available
        ],
    }


def parquet_range_diagnostics(telemetry: dict[str, Any] | None) -> dict[str, Any]:
    """Require the Engine to report complete logical Parquet range telemetry."""
    scans = telemetry.get("scans") if isinstance(telemetry, dict) else None
    if not scans or not isinstance(scans, list):
        return {"status": "missing", "reason": "query telemetry has no scan records"}
    fields = (
        "local_parquet_range_count", "local_parquet_range_delivered_bytes",
        "local_parquet_range_union_bytes", "local_parquet_range_gap_count",
        "local_parquet_range_gap_bytes", "local_parquet_range_max_gap_bytes",
        "local_parquet_range_gaps_le_4k", "local_parquet_range_gaps_le_16k",
        "local_parquet_range_gaps_le_64k", "local_parquet_range_gaps_le_256k",
        "local_parquet_range_gaps_le_1m",
    )
    missing = [index for index, scan in enumerate(scans) if not isinstance(scan, dict)
               or scan.get("local_parquet_range_diagnostics_enabled") is not True
               or any(not isinstance(scan.get(field), int) for field in fields)
               or not isinstance(scan.get("local_parquet_ranges_truncated"), bool)]
    if missing:
        return {
            "status": "missing",
            "reason": "the serving image did not expose enabled range diagnostics for every scan",
            "scans_missing_or_disabled": missing,
        }
    if any(scan["local_parquet_ranges_truncated"] for scan in scans):
        return {
            "status": "truncated",
            "reason": "the retained range sample was truncated; union and gap summary is incomplete",
            "scan_count": len(scans),
        }
    return {
        "status": "complete",
        "scan_count": len(scans),
        **{field: sum(scan[field] for scan in scans) for field in fields},
    }


def sample_container_cgroup(container: str) -> dict[str, Any]:
    """Read cumulative CPU and memory counters outside the SQL timing window."""
    script = (
        "for f in /sys/fs/cgroup/cpu.stat /sys/fs/cgroup/memory.current "
        "/sys/fs/cgroup/memory.peak /sys/fs/cgroup/cpu/cpuacct.usage "
        "/sys/fs/cgroup/cpu,cpuacct/cpuacct.usage "
        "/sys/fs/cgroup/memory/memory.usage_in_bytes "
        "/sys/fs/cgroup/memory/memory.max_usage_in_bytes; do "
        "if [ -r \"$f\" ]; then printf '@@FILE@@%s\\n' \"$f\"; cat \"$f\"; fi; done"
    )
    try:
        result = subprocess.run(
            ["docker", "exec", container, "/bin/sh", "-c", script],
            capture_output=True, text=True, timeout=10,
        )
    except (OSError, subprocess.SubprocessError) as error:
        return {
            "cpu_usage_seconds": None,
            "memory_current_bytes": None,
            "memory_peak_bytes": None,
            "sampled_at_monotonic": time.monotonic(),
            "error": f"cgroup sample failed: {type(error).__name__}: {error}",
        }
    sampled = time.monotonic()
    values = parse_cgroup_snapshot(result.stdout)
    values["sampled_at_monotonic"] = sampled
    if result.returncode != 0:
        values["error"] = (result.stderr or result.stdout or f"docker exec exited {result.returncode}").strip()
    if all(values.get(key) is None for key in ("cpu_usage_seconds", "memory_current_bytes", "memory_peak_bytes")):
        values["error"] = values.get("error") or "container exposed no supported cgroup CPU/memory counters"
    return values


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def delta_snapshot(root: Path, version: int | None = None) -> dict[str, Any]:
    """Replay Delta add/remove actions through one immutable JSON log version."""
    import pyarrow.parquet as pq

    root = root.resolve(strict=True)
    logs = sorted((root / "_delta_log").glob("*.json"))
    versioned = []
    for log in logs:
        match = re.fullmatch(r"(\d{20})\.json", log.name)
        if match:
            versioned.append((int(match.group(1)), log))
    if not versioned:
        raise ValueError(f"No Delta JSON commit logs under {root}")
    latest = max(v for v, _ in versioned)
    chosen = latest if version is None else version
    if chosen < 0 or chosen > latest:
        raise ValueError(f"Requested Delta version {chosen} is outside 0..{latest}")

    active: dict[str, dict[str, Any]] = {}
    selected_logs = []
    for log_version, log in versioned:
        if log_version > chosen:
            break
        raw = log.read_bytes()
        selected_logs.append({"version": log_version, "name": log.name, "sha256": sha256_bytes(raw)})
        for line_number, line in enumerate(raw.splitlines(), start=1):
            if not line:
                continue
            try:
                action = json.loads(line)
            except json.JSONDecodeError as error:
                raise ValueError(f"Invalid Delta action in {log.name}:{line_number}") from error
            if "add" in action:
                item = action["add"]
                relative = PurePosixPath(item["path"])
                if relative.is_absolute() or ".." in relative.parts or not relative.parts:
                    raise ValueError(f"Unsafe Delta data path: {item.get('path')!r}")
                active[relative.as_posix()] = item
            if "remove" in action:
                active.pop(action["remove"].get("path", ""), None)

    if not active:
        raise ValueError(f"Delta version {chosen} has no active data files")
    files = []
    total_rows = 0
    total_bytes = 0
    for relative, add in sorted(active.items()):
        source = root.joinpath(*PurePosixPath(relative).parts).resolve(strict=True)
        if not source.is_relative_to(root) or not source.is_file():
            raise ValueError(f"Delta active file escapes table root or is not a file: {relative}")
        metadata = pq.read_metadata(source)
        footer_rows = metadata.num_rows
        log_stats = json.loads(add.get("stats") or "{}")
        log_rows = log_stats.get("numRecords")
        if log_rows is not None and int(log_rows) != footer_rows:
            raise ValueError(f"Delta log/footer row mismatch for {relative}: {log_rows} vs {footer_rows}")
        size = source.stat().st_size
        if add.get("size") is not None and int(add["size"]) != size:
            raise ValueError(f"Delta log/footer size mismatch for {relative}")
        files.append({"path": relative, "size_bytes": size, "rows": footer_rows})
        total_rows += footer_rows
        total_bytes += size
    manifest = {"version": chosen, "files": files}
    return {
        "root": str(root),
        "version": chosen,
        "latest_version": latest,
        "log_manifest": selected_logs,
        "log_manifest_sha256": sha256_bytes(json.dumps(selected_logs, sort_keys=True, separators=(",", ":")).encode()),
        "active_file_count": len(files),
        "active_rows_from_footers": total_rows,
        "active_bytes": total_bytes,
        "active_file_manifest_sha256": sha256_bytes(json.dumps(manifest, sort_keys=True, separators=(",", ":")).encode()),
        "files": files,
    }


def arrow_type_to_sql(field: Any) -> str:
    import pyarrow as pa

    typ = field.type
    if pa.types.is_date(typ):
        return "DATE"
    if pa.types.is_string(typ) or pa.types.is_large_string(typ):
        return "VARCHAR"
    if pa.types.is_int64(typ):
        return "BIGINT"
    if pa.types.is_int32(typ):
        return "INTEGER"
    if pa.types.is_boolean(typ):
        return "BOOLEAN"
    if pa.types.is_floating(typ):
        return "DOUBLE"
    raise ValueError(f"Unsupported benchmark column type {field.name}: {typ}")


def read_schema(root: Path, snapshot: dict[str, Any]) -> list[dict[str, str]]:
    import pyarrow.parquet as pq

    file = snapshot["files"][0]["path"]
    schema = pq.read_schema(root.joinpath(*PurePosixPath(file).parts))
    columns = [{"name": field.name, "sql_type": arrow_type_to_sql(field)} for field in schema]
    if not columns:
        raise ValueError("Delta Parquet schema is empty")
    for entry in snapshot["files"][1:]:
        candidate = pq.read_schema(root.joinpath(*PurePosixPath(entry["path"]).parts))
        if candidate != schema:
            raise ValueError(f"Active Delta files do not have one identical schema: {entry['path']}")
    return columns


def trino_lake_host_root(trino_info: dict[str, Any]) -> Path:
    """Resolve the host directory visible to Trino at /qualification-lake."""
    mounts = [
        mount for mount in trino_info.get("Mounts", [])
        if mount.get("Destination") == "/qualification-lake"
    ]
    if len(mounts) != 1:
        raise RuntimeError(
            "Trino must have exactly one /qualification-lake mount; "
            f"found {len(mounts)}"
        )
    mount = mounts[0]
    if mount.get("Type") != "bind":
        raise RuntimeError(
            "The local 504M runner requires /qualification-lake to be a host bind mount "
            "so it can hardlink the exact Parquet files"
        )
    source = mount.get("Source")
    if not isinstance(source, str) or not source.strip():
        raise RuntimeError("Trino /qualification-lake bind mount has no host source path")
    try:
        root = Path(source).resolve(strict=True)
    except OSError as error:
        raise RuntimeError(
            f"Trino /qualification-lake host path is unavailable: {source}"
        ) from error
    if not root.is_dir():
        raise RuntimeError(f"Trino /qualification-lake host path is not a directory: {root}")
    return root


_DIRECT_SUM_IDENTIFIERS = r"(?:[A-Za-z_][A-Za-z0-9_]*\.)*[A-Za-z_][A-Za-z0-9_]*"


def direct_local_delta_sum_shape(sql: str, schema: list[dict[str, str]]) -> bool:
    """Check the narrow direct-scan SUM shape; this does not observe the chosen plan."""
    core = re.split(r"\b(?:ORDER\s+BY|LIMIT)\b", sql.strip().rstrip(";"), maxsplit=1, flags=re.I)[0]
    identifier = _DIRECT_SUM_IDENTIFIERS
    direct_columns = rf"{identifier}(?:\s*,\s*{identifier})*"
    match = re.fullmatch(
        rf"\s*SELECT\s+(?:(?P<group>{direct_columns})\s*,\s*)?"
        rf"SUM\s*\(\s*(?P<sum>{identifier})\s*\)"
        rf"(?:\s+AS\s+(?:{identifier}|\"[^\"]+\"))?\s+"
        rf"FROM\s+{identifier}"
        # Keep this static classifier conservative. The specialized reader
        # accepts exact scan filters; recognizing a simple column = string
        # literal lets the F03 qualification report reflect that supported
        # shape without claiming arbitrary WHERE expressions are eligible.
        rf"(?:\s+WHERE\s+(?P<filter_column>{identifier})\s*=\s*'(?:(?:'')|[^'])*')?"
        rf"(?:\s+GROUP\s+BY\s+(?P<group_by>{direct_columns}))?\s*",
        core,
        flags=re.I,
    )
    if not match:
        return False
    group, sum_column, group_by, filter_column = match.group(
        "group", "sum", "group_by", "filter_column",
    )
    if bool(group) != bool(group_by):
        return False
    fields = {field["name"].casefold(): field["sql_type"].upper() for field in schema}
    if fields.get(sum_column.casefold().split(".")[-1]) != "BIGINT":
        return False
    if filter_column and filter_column.casefold().split(".")[-1] not in fields:
        return False
    if group:
        group_columns = [name.strip().casefold().split(".")[-1] for name in group.split(",")]
        group_by_columns = [name.strip().casefold().split(".")[-1] for name in group_by.split(",")]
        if group_columns != group_by_columns or any(fields.get(name) != "VARCHAR" for name in group_columns):
            return False
    return True


def local_delta_reader_configuration(
    *, local_parallelism: int, requested_readers: int, file_count: int,
    direct_sum_shape_eligible: bool, parallel_aggregation: bool,
) -> dict[str, Any]:
    """Record configured limits; query scan telemetry records observed overlap."""
    # Read-ahead is an I/O concurrency control and can exceed the CPU-lane
    # setting. The Engine independently caps the requested value at eight.
    cap = min(requested_readers, MAX_LOCAL_DELTA_READERS, file_count)
    file_count_eligible = 2 <= file_count <= 256
    return {
        "local_parallelism": local_parallelism,
        "local_delta_parallel_readers_requested": requested_readers,
        "active_delta_file_count": file_count,
        "direct_local_delta_sum_shape_eligible": direct_sum_shape_eligible,
        "direct_local_delta_reader_file_count_eligible": file_count_eligible,
        "direct_local_delta_parallel_read_configured_eligible": (
            direct_sum_shape_eligible and file_count_eligible and requested_readers > 1 and cap > 1
        ),
        "configured_reader_cap": cap,
        "reader_cap_independent_of_cpu_parallelism": True,
        "local_delta_parallel_aggregation_enabled": parallel_aggregation,
        "thread_activity_observed": None,
        "max_concurrent_reader_calls_observed": None,
        "interpretation": (
            "Configured read-ahead cap is independent of local CPU parallelism and is an upper bound. "
            "Each queued Arrow batch reserves query memory. Scan telemetry records the observed "
            "maximum overlapping next_batch calls when available."
        ),
    }


def stage_hardlinks(root: Path, snapshot: dict[str, Any], staging: Path) -> dict[str, Any]:
    """Stage Delta logs and hardlink active data files for both engine readers."""
    staging.mkdir(parents=True, exist_ok=False)
    try:
        staged_log = staging / "_delta_log"
        staged_log.mkdir()
        copied_logs = []
        for entry in snapshot["log_manifest"]:
            source_log = root / "_delta_log" / entry["name"]
            target_log = staged_log / entry["name"]
            shutil.copy2(source_log, target_log)
            digest = sha256_bytes(target_log.read_bytes())
            if digest != entry["sha256"]:
                raise RuntimeError(f"Staged Delta log differs from source: {entry['name']}")
            copied_logs.append({"version": entry["version"], "name": entry["name"], "sha256": digest})
        staged_log_manifest = sha256_bytes(json.dumps(copied_logs, sort_keys=True, separators=(",", ":")).encode())
        if staged_log_manifest != snapshot["log_manifest_sha256"]:
            raise RuntimeError("Staged Delta log manifest differs from source snapshot")

        expected = []
        for entry in snapshot["files"]:
            if len(PurePosixPath(entry["path"]).parts) != 1:
                raise ValueError("This 504M qualification table is expected to have flat, non-partitioned active files")
            source = root.joinpath(*PurePosixPath(entry["path"]).parts)
            target = staging / Path(entry["path"]).name
            if target.name in expected:
                raise ValueError(f"Duplicate active-file basename cannot be staged safely: {target.name}")
            expected.append(target.name)
            os.link(source, target)
            if not os.path.samefile(source, target):
                raise RuntimeError(f"Staged data is not a hardlink to source: {entry['path']}")
        staged = sorted(p.name for p in staging.iterdir() if p.is_file())
        if staged != sorted(expected):
            raise RuntimeError("Staged file set differs from the active Delta file set")
    except Exception:
        shutil.rmtree(staging, ignore_errors=True)
        raise
    return {
        "directory": str(staging),
        "files": len(staged),
        "hardlink_verified_count": len(staged),
        "manifest_sha256": snapshot["active_file_manifest_sha256"],
        "source_delta_log_manifest_sha256": snapshot["log_manifest_sha256"],
        "staged_delta_log_manifest_sha256": staged_log_manifest,
        "delta_logs_copied": len(copied_logs),
    }


def normalize_value(value: Any) -> Any:
    if isinstance(value, (date, datetime)):
        return value.isoformat()
    if isinstance(value, tuple):
        return [normalize_value(v) for v in value]
    if isinstance(value, list):
        return [normalize_value(v) for v in value]
    return value


def normalize_type(type_code: Any) -> str:
    if isinstance(type_code, (tuple, list)) and type_code:
        type_code = type_code[0]
    value = str(type_code).lower()
    aliases = {
        "date32": "date", "date": "date", "utf8": "varchar", "varchar": "varchar",
        "string": "varchar", "int64": "bigint", "bigint": "bigint",
        "int32": "integer", "integer": "integer", "bool": "boolean",
        "boolean": "boolean", "double": "double", "float64": "double",
    }
    for key, normalized in aliases.items():
        if value == key or value.startswith(key + "("):
            return normalized
    return value


def free_port() -> int:
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def wait_for_engine(url: str, process_name: str, timeout: float = 90) -> None:
    import requests

    deadline = time.monotonic() + timeout
    last = None
    while time.monotonic() < deadline:
        state = subprocess.run(["docker", "inspect", "-f", "{{.State.Running}}", process_name], capture_output=True, text=True)
        if state.returncode != 0 or state.stdout.strip() != "true":
            logs = subprocess.run(["docker", "logs", "--tail", "80", process_name], capture_output=True, text=True)
            raise RuntimeError(f"Kaveon container exited before health check:\n{logs.stdout}\n{logs.stderr}")
        try:
            response = requests.get(url + "/health", timeout=2)
            if response.ok:
                return
            last = f"HTTP {response.status_code}"
        except requests.RequestException as error:
            last = str(error)
        time.sleep(0.5)
    raise TimeoutError(f"Kaveon health timeout; last error: {last}")


def kaveon_execute(session: Any, base: str, headers: dict[str, str], sql: str, capture_telemetry: bool = False):
    """Run one statement, fetch every page, capture history, and release it.

    The elapsed interval ends when the last result page arrives. Result cleanup
    is coordinator maintenance, not client-visible query completion.
    """
    import requests

    started = time.perf_counter()
    query_id = None
    released = False
    try:
        response = session.post(base + "/v1/statement", headers=headers,
                                json={"query": sql, "result_delivery": "paged", "settings": {"result_cache": False}},
                                timeout=300)
        payload = response.json()
        if not response.ok or payload.get("error") or payload.get("state") != "FINISHED":
            raise RuntimeError(f"Kaveon statement failed (HTTP {response.status_code}): {payload}")
        query_id = payload.get("id")
        if not query_id:
            raise RuntimeError("Kaveon response did not include a query ID")
        columns = [{"name": c.get("name"), "type": normalize_type(c.get("type", ""))} for c in payload.get("columns", [])]
        rows = list(payload.get("data") or [])
        next_uri = payload.get("next_uri")
        while next_uri:
            page_response = session.get(base + next_uri, headers=headers, timeout=120)
            page_response.raise_for_status()
            page = page_response.json()
            rows.extend(page.get("data") or [])
            next_uri = page.get("next_uri")
        elapsed_pre_diagnostics = time.perf_counter() - started
        telemetry = None
        if capture_telemetry:
            try:
                history_response = session.get(base + "/v1/query/" + query_id, headers=headers, timeout=10)
                history_response.raise_for_status()
                from same_files import bounded_query_telemetry
                telemetry = bounded_query_telemetry(history_response.json())
            except Exception as error:
                telemetry = {"error": str(error), "stages": [], "tasks": []}
        release = session.delete(base + "/v1/query/" + query_id, headers=headers, timeout=60)
        release.raise_for_status()
        released = True
        elapsed_ms = elapsed_pre_diagnostics * 1000
        return columns, [normalize_value(row) for row in rows], elapsed_ms, telemetry
    finally:
        if query_id and not released:
            with contextlib.suppress(Exception):
                cleanup = session.delete(base + "/v1/query/" + query_id, headers=headers, timeout=30)
                cleanup.raise_for_status()


def execute_protocol_query(*, host: str, port: int, catalog: str, schema: str, sql: str,
                           kaveon_base: str | None = None, capture_telemetry: bool = False):
    """Use the same Trino DBAPI protocol/client for both engines.

    Kaveon query history is inspected by the Trino query ID before DELETE, and
    diagnostics and result cleanup are kept out of client-visible query time.
    Cleanup latency is returned separately. Every call creates and closes one
    fresh DBAPI connection on both sides.
    """
    import requests
    import trino

    started = time.perf_counter()
    connection = trino.dbapi.connect(
        host=host, port=port, user="qualification", catalog=catalog, schema=schema,
        request_timeout=300,
        session_properties={"result_cache": "false"} if kaveon_base else None,
    )
    query_id = None
    elapsed_ms = None
    telemetry = None
    result_release_ms = None
    try:
        cursor = connection.cursor()
        cursor.execute(sql)
        description = cursor.description or []
        columns = [{"name": col[0], "type": normalize_type(col[1])} for col in description]
        rows = [list(row) for row in cursor.fetchall()]
        query_id = cursor.query_id
        if kaveon_base and not query_id:
            raise RuntimeError("Kaveon Trino protocol response did not include a query ID")
        elapsed_before_diagnostics = time.perf_counter() - started
        if kaveon_base and query_id:
            if capture_telemetry:
                try:
                    history = requests.get(f"{kaveon_base}/v1/query/{query_id}", timeout=10)
                    history.raise_for_status()
                    from same_files import bounded_query_telemetry
                    telemetry = bounded_query_telemetry(history.json())
                except Exception as error:
                    telemetry = {"error": str(error), "stages": [], "tasks": []}
            # `elapsed_ms` ends at full result delivery, matching Trino's
            # cursor.fetchall() boundary. The DELETE below releases Kaveon's
            # retained result pages and has no Trino counterpart, so measure
            # it separately instead of charging it to query latency.
            result_release_started = time.perf_counter()
            release = requests.delete(f"{kaveon_base}/v1/query/{query_id}", timeout=30)
            if release.status_code not in (200, 204, 404):
                release.raise_for_status()
            result_release_ms = (time.perf_counter() - result_release_started) * 1000
            if capture_telemetry and telemetry is not None:
                telemetry["query_id"] = query_id
                telemetry["query_release_status"] = release.status_code
            elapsed_ms = elapsed_before_diagnostics * 1000
        else:
            # Preserve Trino's final query counters alongside matched latency
            # samples. These explain scan/CPU differences without changing the
            # result protocol or adding work to the timed query interval.
            raw_stats = cursor.stats or {}
            stats_keys = (
                "state", "scheduled", "totalSplits", "completedSplits",
                "cpuTimeMillis", "wallTimeMillis", "elapsedTimeMillis",
                "processedRows", "processedBytes", "physicalInputBytes",
                "physicalInputRows", "physicalInputDataSize",
                "physicalInputPositions", "processedInputDataSize",
                "processedInputPositions", "peakUserMemoryBytes",
                "peakUserMemoryReservation", "peakTotalMemoryReservation",
                "spilledBytes", "spilledDataSize", "internalNetworkInputBytes",
            )
            if isinstance(raw_stats, dict):
                telemetry = {
                    "trino_query_id": cursor.query_id,
                    "trino_stats": {key: raw_stats[key] for key in stats_keys if key in raw_stats},
                }
            elapsed_ms = elapsed_before_diagnostics * 1000
        return columns, [normalize_value(row) for row in rows], elapsed_ms, telemetry, query_id, result_release_ms
    finally:
        connection.close()


def run(args: argparse.Namespace) -> dict[str, Any]:
    import requests
    import trino
    import pyarrow.parquet as pq

    delta_root = args.delta_table.resolve(strict=True)
    snapshot = delta_snapshot(delta_root, args.delta_version)
    if snapshot["version"] != snapshot["latest_version"]:
        raise ValueError("Kaveon registers the latest Delta snapshot; historical versions cannot be compared with this runner")
    if snapshot["active_rows_from_footers"] != TARGET_ROWS:
        raise ValueError(f"Expected exactly {TARGET_ROWS:,} active rows; found {snapshot['active_rows_from_footers']:,}")
    columns = read_schema(delta_root, snapshot)
    fixture = json.loads(args.fixture.read_text(encoding="utf-8"))
    by_id = {entry["id"]: entry for entry in fixture["statements"]}
    query_ids = list(dict.fromkeys(args.query_id or DEFAULT_QUERY_IDS))
    queries = []
    for query_id in ([] if args.smoke_only else query_ids):
        if query_id == "count_distinct_user_id":
            queries.append({"id": query_id, "sql": f"SELECT COUNT(DISTINCT user_id) AS distinct_users FROM {TABLE_REF}"})
        else:
            item = by_id.get(query_id)
            if item is None:
                raise ValueError(f"Unknown scale-suite query id {query_id!r}")
            queries.append({"id": query_id, "sql": item["sql"]})

    run_id = secrets.token_hex(6)
    schema_name = "scale_" + run_id
    container_name = "kaveon-scale-504m-" + run_id
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=True)
    source_data_root = args.data_root.resolve(strict=True)
    if not delta_root.is_relative_to(source_data_root):
        raise ValueError(f"Delta table must live under the source data root: {source_data_root}")
    image_info = json.loads(subprocess.check_output(["docker", "image", "inspect", args.docker_image], text=True))[0]
    trino_info = json.loads(subprocess.check_output(["docker", "inspect", TRINO_CONTAINER], text=True))[0]
    trino_limits = {"NanoCpus": trino_info["HostConfig"].get("NanoCpus"), "Memory": trino_info["HostConfig"].get("Memory")}
    if not trino_info["State"]["Running"] or trino_limits != {"NanoCpus": CPU_LIMIT * 1_000_000_000, "Memory": MEMORY_LIMIT}:
        raise RuntimeError(f"Trino reference must be running with exactly 4 CPU/8 GiB; found {trino_limits}")
    lake_root = trino_lake_host_root(trino_info)
    staged_dir = lake_root / schema_name / "events"
    staging_info = stage_hardlinks(delta_root, snapshot, staged_dir)
    active_delta_file_count = len(snapshot["files"])
    direct_delta_shape_eligible_query_ids = [
        item["id"] for item in queries if direct_local_delta_sum_shape(item["sql"], columns)
    ]
    configured_reader_cap = min(args.local_delta_parallel_readers, active_delta_file_count)
    configured_parallel_read_query_ids = (
        direct_delta_shape_eligible_query_ids
        if args.local_delta_parallel_readers > 1
        and configured_reader_cap > 1
        and 2 <= active_delta_file_count <= 256
        else []
    )
    # Both readers now traverse the same host directory and file inodes. The
    # Engine sees the staged Delta log and active files; Trino's Hive table
    # sees only the same active Parquet files through external_location.
    engine_mount_root = staged_dir.parent
    port = free_port()
    base = f"http://127.0.0.1:{port}"
    headers: dict[str, str] = {}
    env = {
        "KAVEON_NODE_ID": "scale-504m-" + run_id,
        "KAVEON_ENVIRONMENT": "qualification",
        "KAVEON_COORDINATOR": "true",
        "KAVEON_HTTP_PORT": "8080",
        "KAVEON_BIND_HOST": "0.0.0.0",
        "KAVEON_INSECURE_DEVELOPMENT": "true",
        "KAVEON_DATA_DIR": "/data",
        "KAVEON_ADVERTISED_URI": f"http://127.0.0.1:{port}",
        "KAVEON_DISCOVERY_URI": f"http://127.0.0.1:{port}",
        "KAVEON_CATALOG_DIR": "/tmp/catalogs",
        "KAVEON_CATALOG_DATABASE_PATH": "/tmp/catalog.db",
        "KAVEON_LOCAL_PARALLELISM": str(args.local_parallelism),
        "KAVEON_LOCAL_DELTA_PARALLEL_READERS": str(args.local_delta_parallel_readers),
        "KAVEON_LOCAL_DELTA_PARALLEL_AGGREGATION": str(args.local_delta_parallel_aggregation).lower(),
        "KAVEON_PARTIAL_ROUND_ROBIN": str(args.partial_round_robin).lower(),
        "KAVEON_LOCAL_PARQUET_BUFFER_CAPACITY": str(args.local_parquet_buffer_capacity),
        "KAVEON_LOCAL_PARQUET_MMAP": str(args.local_parquet_mmap).lower(),
        "KAVEON_DICTIONARY_UTF8_EQ_KEY_FAST_PATH": os.environ.get(
            "KAVEON_DICTIONARY_UTF8_EQ_KEY_FAST_PATH", "true"
        ).strip().lower(),
        "KAVEON_LATE_MATERIALISATION": args.late_materialisation,
        "KAVEON_DELTA_BATCH_SIZE": str(args.delta_batch_size),
        "KAVEON_QUERY_MEMORY_LIMIT_BYTES": str(4 * 1024**3),
        "KAVEON_MEMORY_ADMISSION_LIMIT_BYTES": str(6 * 1024**3),
    }
    utf8_view_enabled = bool(args.utf8_view)
    if utf8_view_enabled:
        # This is a presence-based Engine experiment switch; do not pass a
        # false string because the reader treats any present value as enabled.
        env["KAVEON_USE_UTF8_VIEW"] = "1"
    scan_cpu_timing_enabled = os.environ.get("KAVEON_SCAN_CPU_TIMING", "").strip().lower() in {
        "1", "true", "on", "yes",
    }
    if scan_cpu_timing_enabled:
        env["KAVEON_SCAN_CPU_TIMING"] = "1"
    parquet_range_diagnostics_enabled = args.parquet_range_diagnostics
    if parquet_range_diagnostics_enabled:
        env["KAVEON_PARQUET_RANGE_DIAGNOSTICS"] = "1"
    report: dict[str, Any] = {
        "run_id": run_id,
        "state": "starting",
        "started_at_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "scope": "Local matched single-node query comparison; not cloud evidence or an engine-wide performance claim.",
        "workload": "Kaveon reads Delta snapshot directly; Trino Hive reads hardlinks to exactly the same active Parquet payloads. Metadata resolution differs.",
        "source_data_root": str(source_data_root),
        "engine_data_mount": str(engine_mount_root),
        "data_snapshot": {k: v for k, v in snapshot.items() if k != "files"},
        "schema": columns,
        "trino_staging": staging_info,
        "resources": {"kaveon": {"cpus": CPU_LIMIT, "memory_bytes": MEMORY_LIMIT}, "trino": {"cpus": CPU_LIMIT, "memory_bytes": MEMORY_LIMIT}, "trino_runtime_limits": trino_limits},
        "images": {"kaveon_reference": args.docker_image, "kaveon_image_id": image_info["Id"], "trino_image_id": trino_info["Image"], "trino_name": TRINO_CONTAINER},
        "versions": {},
        "cache_note": "Kaveon result cache is disabled via Trino session property. First execution is labeled initial; host page-cache state is unknown. Later repetitions are warm-process runs, not guaranteed warm storage.",
        "timing_contract": {
            "query_latency": "Fresh client connection through receipt of the final result row; includes client-visible result paging on both engines.",
            "excluded_from_query_latency": "Post-query diagnostics and Kaveon's result-page DELETE cleanup request.",
            "cleanup_metric": "Kaveon result_release_ms is recorded separately in each run's resource sample; Trino has no corresponding DELETE and records null.",
        },
        "warmups": args.warmups,
        "repetitions": args.repetitions,
        "scan_configuration": {
            "delta_batch_size_rows": args.delta_batch_size,
            "local_parquet_buffer_capacity_bytes": args.local_parquet_buffer_capacity,
            "local_parquet_mmap": args.local_parquet_mmap,
            "dictionary_utf8_eq_key_fast_path": env[
                "KAVEON_DICTIONARY_UTF8_EQ_KEY_FAST_PATH"
            ] not in {"0", "false", "off", "no"},
            "local_parallelism": args.local_parallelism,
            "scan_cpu_timing_enabled": scan_cpu_timing_enabled,
            "parquet_range_diagnostics_enabled": parquet_range_diagnostics_enabled,
            "local_delta_parallel_readers_requested": args.local_delta_parallel_readers,
            "active_delta_file_count": active_delta_file_count,
            "direct_local_delta_reader_file_count_eligible": 2 <= active_delta_file_count <= 256,
            "configured_reader_cap": configured_reader_cap,
            "direct_local_delta_sum_shape_eligible_query_ids": direct_delta_shape_eligible_query_ids,
            "direct_local_delta_parallel_read_configured_eligible_query_ids": configured_parallel_read_query_ids,
            "local_delta_parallel_aggregation": args.local_delta_parallel_aggregation,
            "partial_round_robin_dispatch": args.partial_round_robin,
            "late_materialisation": args.late_materialisation,
            "utf8_view_enabled": utf8_view_enabled,
            "local_delta_parallel_readers_eligible_file_range": [2, 256],
            "reader_configuration_interpretation": (
                "configured cap is an upper bound; query scan telemetry records the observed "
                "maximum overlapping next_batch calls when available"
            ),
        },
        "query_results": [],
        "resource_sampling": {
            "scope": "Main benchmark queries only; container cgroup cumulative CPU counters and memory high-water/current counters are sampled immediately before and after each query. Sampling commands run outside the reported query timer.",
            "cpu_limit_cores": CPU_LIMIT,
            "memory_limit_bytes": MEMORY_LIMIT,
            "setup_and_schema_probe_resource_usage_included": False,
            "limitation": "Docker exec sampling contributes a small amount to the container counters; CPU deltas are approximate. Container memory_peak_bytes is a lifetime high-water mark, and new_peak_bytes_during_interval is populated only when that high-water mark increases during the query interval.",
        },
    }
    report_path = output / "report.json"

    def save_progress(state: str) -> None:
        report["state"] = state
        report["updated_at_utc"] = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
        report["completed_queries"] = len(report["query_results"])
        atomic_write_json(report_path, report)

    save_progress("starting")
    created_kaveon = False
    created_trino = False
    trino_conn = None
    engine_started = False
    failure: BaseException | None = None
    try:
        command = ["docker", "run", "--detach", "--name", container_name, "--cpus", str(CPU_LIMIT), "--memory", "8g",
                   "-p", f"127.0.0.1:{port}:8080", "--mount", f"type=bind,source={engine_mount_root},target=/data,readonly"]
        for key, value in env.items():
            command.extend(["-e", f"{key}={value}"])
        command.append(args.docker_image)
        subprocess.check_call(command, stdout=subprocess.DEVNULL)
        engine_started = True
        wait_for_engine(base, container_name)
        engine_info = json.loads(subprocess.check_output(["docker", "inspect", container_name], text=True))[0]
        engine_limits = {"NanoCpus": engine_info["HostConfig"].get("NanoCpus"), "Memory": engine_info["HostConfig"].get("Memory")}
        if engine_limits != {"NanoCpus": CPU_LIMIT * 1_000_000_000, "Memory": MEMORY_LIMIT}:
            raise RuntimeError(f"Kaveon runtime did not get exactly 4 CPU/8 GiB: {engine_limits}")
        report["resources"]["kaveon_runtime_limits"] = engine_limits
        report["images"]["kaveon_runtime_image_id"] = engine_info["Image"]
        with requests.Session() as session:
            for ddl in (
                "CREATE CATALOG IF NOT EXISTS Kaveon WITH (storage = 'local', base_path = '/data')",
                "CREATE SCHEMA IF NOT EXISTS Kaveon.usage",
                "CREATE TABLE IF NOT EXISTS Kaveon.usage.kaveon_events_enriched WITH (location = 'events', format = 'delta')",
            ):
                kaveon_execute(session, base, headers, ddl)
        created_kaveon = True
        columns_sql = ", ".join(f'"{c["name"]}" {c["sql_type"]}' for c in columns)
        trino_conn = trino.dbapi.connect(host="127.0.0.1", port=TRINO_PORT, user="qualification", catalog="lake", schema="default", request_timeout=300)
        trino_cursor = trino_conn.cursor()
        trino_version = trino_cursor.execute("SELECT version()").fetchone()[0]
        active_nodes = trino_cursor.execute("SELECT COUNT(*) FROM system.runtime.nodes WHERE state = 'active'").fetchone()[0]
        if active_nodes != 1:
            raise RuntimeError(f"Trino reference is not single-node: {active_nodes} active nodes")
        report["versions"] = {"trino": trino_version, "trino_active_nodes": active_nodes, "kaveon_engine_image": args.docker_image}
        trino_cursor.execute(f"CREATE SCHEMA lake.{schema_name}").fetchall()
        created_trino = True
        trino_cursor.execute(
            f"CREATE TABLE lake.{schema_name}.events ({columns_sql}) WITH "
            f"(format='PARQUET', external_location='local:///qualification-lake/{schema_name}/events')"
        ).fetchall()

        schema_checks: dict[str, Any] = {}
        expected_schema = [{"name": c["name"], "type": normalize_type(c["sql_type"])} for c in columns]
        trino_schema, _, _, _, _, _ = execute_protocol_query(
            host="127.0.0.1", port=TRINO_PORT, catalog="lake", schema=schema_name,
            sql="SELECT * FROM events LIMIT 0",
        )
        kaveon_schema, _, _, telemetry, _, _ = execute_protocol_query(
            host="127.0.0.1", port=port, catalog="Kaveon", schema="usage",
            sql="SELECT * FROM kaveon_events_enriched LIMIT 0", kaveon_base=base,
            capture_telemetry=True,
        )
        schema_checks["trino"] = {"passed": trino_schema == expected_schema, "actual": trino_schema}
        schema_checks["kaveon"] = {"passed": kaveon_schema == expected_schema, "actual": kaveon_schema, "telemetry": telemetry}
        report["schema_checks"] = schema_checks
        if not all(entry["passed"] for entry in schema_checks.values()):
            raise RuntimeError("Engine result schema differs from the Parquet source contract")
        save_progress("running")

        trino_name = f"lake.{schema_name}.events"
        kaveon_name = "Kaveon.usage.kaveon_events_enriched"

        def execute_measured(engine: str, execute):
            container = container_name if engine == "kaveon" else TRINO_CONTAINER
            before = sample_container_cgroup(container)
            try:
                result = execute()
            except BaseException as error:
                after = sample_container_cgroup(container)
                with contextlib.suppress(Exception):
                    error.resource_sample = resource_delta(before, after, CPU_LIMIT)
                raise
            after = sample_container_cgroup(container)
            return (*result, resource_delta(before, after, CPU_LIMIT))

        def append_query_progress(record: dict[str, Any]) -> None:
            report["query_results"].append(record)
            report["last_completed_query"] = record["id"]
            save_progress("running")

        if args.smoke_only:
            queries = [{"id": "protocol_smoke_first_row", "sql": "SELECT event_date, surface FROM usage.kaveon_events_enriched LIMIT 1"}]
        for query_index, item in enumerate(queries):
            sql = item["sql"]
            trino_sql = re.sub(rf"(?i)\b{re.escape(TABLE_REF)}\b", trino_name, sql)
            kaveon_sql = re.sub(rf"(?i)\b{re.escape(TABLE_REF)}\b", kaveon_name, sql)
            if args.smoke_only:
                trino_sql = "SELECT event_date, surface FROM events LIMIT 1"
                kaveon_sql = "SELECT event_date, surface FROM kaveon_events_enriched LIMIT 1"
            record: dict[str, Any] = {
                "id": item["id"], "sql": sql, "initial": {},
                "warm_samples_ms": {"trino": [], "kaveon": []},
                "resource_samples": {"trino": [], "kaveon": []},
                "exact_rows": None, "schema_match": None, "telemetry_sample": None,
                "local_delta_reader_configuration": local_delta_reader_configuration(
                    local_parallelism=args.local_parallelism,
                    requested_readers=args.local_delta_parallel_readers,
                    file_count=active_delta_file_count,
                    direct_sum_shape_eligible=direct_local_delta_sum_shape(sql, columns),
                    parallel_aggregation=args.local_delta_parallel_aggregation,
                ),
            }

            def execute_trino():
                return execute_measured("trino", lambda: execute_protocol_query(
                    host="127.0.0.1", port=TRINO_PORT, catalog="lake", schema=schema_name, sql=trino_sql,
                ))

            def execute_kaveon(capture: bool = False):
                return execute_measured("kaveon", lambda: execute_protocol_query(
                    host="127.0.0.1", port=port, catalog="Kaveon", schema="usage", sql=kaveon_sql,
                    kaveon_base=base, capture_telemetry=capture,
                ))

            # Alternate which engine runs first to reduce systematic order bias.
            initial_order = ["trino", "kaveon"] if query_index % 2 == 0 else ["kaveon", "trino"]
            first = {}
            first_errors = {}
            for engine in initial_order:
                try:
                    if engine == "trino":
                        first[engine] = execute_trino()
                    else:
                        first[engine] = execute_kaveon(capture=True)
                except Exception as error:
                    first_errors[engine] = {
                        "error": str(error),
                        "resource_sample": getattr(error, "resource_sample", None),
                    }
            if first_errors:
                record["initial"] = {
                    engine: {
                        "elapsed_ms": val[2], "schema": val[0], "row_count": len(val[1]),
                        "rows_sha256": sha256_bytes(json.dumps(val[1], sort_keys=True, default=str, separators=(",", ":")).encode()),
                        "query_id": val[4], "result_release_ms": val[5], "resources": val[6],
                        **({"telemetry": val[3]} if engine == "kaveon" else {}),
                    }
                    for engine, val in first.items()
                }
                for engine, val in first.items():
                    record["resource_samples"][engine].append({"phase": "initial", "result_release_ms": val[5], **val[6]})
                for engine, error_details in first_errors.items():
                    if error_details.get("resource_sample"):
                        record["resource_samples"][engine].append({"phase": "initial", **error_details["resource_sample"]})
                record["initial_errors"] = first_errors
                record["passed"] = False
                record["error"] = "One or both engines failed this query"
                append_query_progress(record)
                print(f"FAIL {record['id']}: {first_errors}", flush=True)
                continue
            record["initial"] = {
                engine: {
                    "elapsed_ms": val[2],
                    "state": "first execution; host cache unknown",
                    "schema": val[0],
                    "row_count": len(val[1]),
                    "rows_sha256": sha256_bytes(json.dumps(val[1], sort_keys=True, default=str, separators=(",", ":")).encode()),
                    "query_id": val[4],
                    "result_release_ms": val[5],
                    "resources": val[6],
                    **({"telemetry": val[3]} if engine == "kaveon" else {}),
                }
                for engine, val in first.items()
            }
            kaveon_scans = ((first["kaveon"][3] or {}).get("scans") or [])
            observed_reader_calls = [
                scan["max_concurrent_reader_calls"]
                for scan in kaveon_scans
                if isinstance(scan, dict)
                and isinstance(scan.get("max_concurrent_reader_calls"), int)
            ]
            if observed_reader_calls:
                observed = max(observed_reader_calls)
                config = record["local_delta_reader_configuration"]
                config["max_concurrent_reader_calls_observed"] = observed
                config["thread_activity_observed"] = observed > 0
            for engine in ("trino", "kaveon"):
                record["resource_samples"][engine].append({"phase": "initial", "result_release_ms": first[engine][5], **first[engine][6]})
            if first["trino"][0] != first["kaveon"][0]:
                record["schema_match"] = False
                record["error"] = "Result schema mismatch; schemas and row digests are recorded in initial results"
                append_query_progress(record)
                continue
            if first["trino"][1] != first["kaveon"][1]:
                record["exact_rows"] = False
                record["error"] = "Initial result rows differ exactly"
                append_query_progress(record)
                continue
            record["exact_rows"] = True
            record["schema_match"] = True
            record["telemetry_sample"] = first["kaveon"][3]

            # First execution is separately reported. Warmups and measured
            # repetitions alternate order and are not mixed into that sample.
            for warm_index in range(0 if args.smoke_only else args.warmups):
                order = ["trino", "kaveon"] if (query_index + warm_index) % 2 == 0 else ["kaveon", "trino"]
                for engine in order:
                    try:
                        if engine == "trino":
                            result = execute_trino()
                        else:
                            result = execute_kaveon()
                        record["resource_samples"][engine].append({
                            "phase": "warmup", "index": warm_index + 1,
                            "result_release_ms": result[5], **result[6],
                        })
                    except Exception as error:
                        record.setdefault("warmup_errors", []).append({
                            "engine": engine, "warmup": warm_index + 1, "error": str(error),
                            "resource_sample": getattr(error, "resource_sample", None),
                        })
                        if getattr(error, "resource_sample", None):
                            record["resource_samples"][engine].append({
                                "phase": "warmup_failed", "index": warm_index + 1,
                                **error.resource_sample,
                            })
                        break
                if record.get("warmup_errors"):
                    break
            if record.get("warmup_errors"):
                record["exact_rows"] = False
                record["error"] = "An engine failed during warmup"
                record["passed"] = False
                append_query_progress(record)
                print(f"FAIL {record['id']}: warmup failed", flush=True)
                continue
            for repetition in range(0 if args.smoke_only else args.repetitions):
                order = ["trino", "kaveon"] if (query_index + repetition) % 2 == 0 else ["kaveon", "trino"]
                outputs = {}
                run_errors = {}
                for engine in order:
                    try:
                        if engine == "trino":
                            outputs[engine] = execute_trino()
                        else:
                            outputs[engine] = execute_kaveon(capture=(repetition == args.repetitions - 1))
                    except Exception as error:
                        run_errors[engine] = {
                            "error": str(error),
                            "resource_sample": getattr(error, "resource_sample", None),
                        }
                        if getattr(error, "resource_sample", None):
                            record["resource_samples"][engine].append({
                                "phase": "measured_failed", "repetition": repetition + 1,
                                **error.resource_sample,
                            })
                if run_errors:
                    record.setdefault("repetition_errors", []).append({"repetition": repetition + 1, "errors": run_errors})
                    record["exact_rows"] = False
                    break
                if outputs["trino"][0] != outputs["kaveon"][0] or outputs["trino"][1] != outputs["kaveon"][1]:
                    record["exact_rows"] = False
                    record["schema_match"] = outputs["trino"][0] == outputs["kaveon"][0]
                    record["error"] = f"Result mismatch at warm repetition {repetition + 1}"
                    break
                record["warm_samples_ms"]["trino"].append(outputs["trino"][2])
                record["warm_samples_ms"]["kaveon"].append(outputs["kaveon"][2])
                record["resource_samples"]["trino"].append({
                    "phase": "measured", "repetition": repetition + 1,
                    "result_release_ms": outputs["trino"][5], **outputs["trino"][6],
                })
                record["resource_samples"]["kaveon"].append({
                    "phase": "measured", "repetition": repetition + 1,
                    "result_release_ms": outputs["kaveon"][5], **outputs["kaveon"][6],
                })
                record["telemetry_sample"] = outputs["kaveon"][3] or record["telemetry_sample"]
            if args.parquet_range_diagnostics:
                record["parquet_range_diagnostics"] = parquet_range_diagnostics(record["telemetry_sample"])
                record["parquet_range_diagnostics_passed"] = record["parquet_range_diagnostics"]["status"] == "complete"
            record["warm_median_ms"] = {
                engine: statistics.median(values) if values else None
                for engine, values in record["warm_samples_ms"].items()
            }
            record["kaveon_over_trino_speedup"] = (
                record["warm_median_ms"]["trino"] / record["warm_median_ms"]["kaveon"]
                if record["warm_median_ms"]["trino"] and record["warm_median_ms"]["kaveon"] else None
            )
            record["passed"] = record["exact_rows"] is True and record["schema_match"] is True
            append_query_progress(record)
            print(f"{'PASS' if record['passed'] else 'FAIL'} {record['id']}: {record['warm_median_ms']}", flush=True)
    except BaseException as error:
        failure = error
        interrupted = isinstance(error, (KeyboardInterrupt, SystemExit))
        report["failure"] = {"type": type(error).__name__, "message": str(error)}
        report["failed_at_utc"] = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
        with contextlib.suppress(Exception):
            save_progress("interrupted" if interrupted else "failed")
        raise
    finally:
        if trino_conn:
            with contextlib.suppress(Exception):
                trino_conn.cursor().execute(f"DROP SCHEMA lake.{schema_name} CASCADE").fetchall()
            with contextlib.suppress(Exception):
                trino_conn.close()
        if engine_started:
            subprocess.run(["docker", "rm", "-f", container_name], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=False)
        safe_parent = lake_root.resolve()
        resolved_stage_root = staged_dir.parent.resolve()
        if resolved_stage_root.parent == safe_parent and resolved_stage_root.name == schema_name:
            shutil.rmtree(resolved_stage_root, ignore_errors=True)
        if failure is not None:
            report["cleanup_completed_at_utc"] = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
            with contextlib.suppress(Exception):
                save_progress("interrupted" if isinstance(failure, (KeyboardInterrupt, SystemExit)) else "failed")

    report["workspace"] = {
        "git_head": subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip(),
        "dirty_paths": subprocess.check_output(["git", "status", "--short"], cwd=ROOT, text=True).splitlines(),
        "runner_sha256": sha256_bytes(Path(__file__).read_bytes()),
        "local_only": True,
    }
    resource_summary = {}
    for engine in ("trino", "kaveon"):
        samples = [
            sample
            for query in report["query_results"]
            for sample in query.get("resource_samples", {}).get(engine, [])
        ]
        cpu_samples = [sample for sample in samples if sample.get("cpu_usage_seconds") is not None]
        total_cpu_seconds = sum(sample["cpu_usage_seconds"] for sample in cpu_samples)
        total_sample_span = sum(sample.get("sample_span_seconds", 0) for sample in cpu_samples)
        peaks = [sample["memory_peak_bytes"] for sample in samples if sample.get("memory_peak_bytes") is not None]
        current_memory = [sample["memory_after_bytes"] for sample in samples if sample.get("memory_after_bytes") is not None]
        limits = sorted({limitation for sample in samples for limitation in sample.get("counter_limitations", [])})
        errors = sorted({error for sample in samples for error in sample.get("counter_errors", [])})
        resource_summary[engine] = {
            "sample_count": len(samples),
            "cpu_counter_sample_count": len(cpu_samples),
            "cpu_usage_seconds_total": total_cpu_seconds if cpu_samples else None,
            "sample_span_seconds_total": total_sample_span if cpu_samples else None,
            "average_cpu_cores_used": total_cpu_seconds / total_sample_span if total_sample_span else None,
            "average_cpu_percent_of_container_limit": 100 * total_cpu_seconds / (total_sample_span * CPU_LIMIT) if total_sample_span else None,
            "maximum_observed_container_memory_peak_bytes": max(peaks) if peaks else None,
            "maximum_memory_after_query_bytes": max(current_memory) if current_memory else None,
            "counter_limitations": limits,
            "counter_errors": errors,
        }
    report["resource_summary"] = resource_summary
    report["summary"] = {
        "queries": len(report["query_results"]),
        "exact_and_schema_passed": sum(q.get("passed") is True for q in report["query_results"]),
        "all_exact_and_schema_passed": all(q.get("passed") is True for q in report["query_results"]),
        "parquet_range_diagnostics_requested": args.parquet_range_diagnostics,
        "all_requested_range_diagnostics_passed": (
            all(q.get("parquet_range_diagnostics_passed") is True for q in report["query_results"])
            if args.parquet_range_diagnostics else None
        ),
        "median_speedup_across_queries": statistics.median([q["kaveon_over_trino_speedup"] for q in report["query_results"] if q.get("kaveon_over_trino_speedup") is not None]) if any(q.get("kaveon_over_trino_speedup") is not None for q in report["query_results"]) else None,
    }
    report["finished_at_utc"] = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
    save_progress("complete")
    return report


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--docker-image", default="kaveon-engine:goal-20261127-r8", help="Release Kaveon image under test (default: goal-20261127-r8)")
    parser.add_argument("--delta-table", type=Path, default=DEFAULT_DELTA)
    parser.add_argument("--data-root", type=Path, default=DEFAULT_DATA_ROOT, help="Directory mounted at /data in Kaveon; must contain the Delta table")
    parser.add_argument("--delta-version", type=int)
    parser.add_argument("--fixture", type=Path, default=DEFAULT_FIXTURE)
    parser.add_argument("--query-id", action="append", help="Scale-suite query ID; repeat to select. Default is the representative set.")
    parser.add_argument("--all-fixture-queries", action="store_true", help="Run every statement in scale-suite.json; increases runtime substantially.")
    parser.add_argument("--smoke-only", action="store_true", help="After registering the snapshot, compare one event row over explicit Trino catalog/schema connections; do not run the 504M corpus.")
    parser.add_argument("--warmups", type=int, default=1)
    parser.add_argument("--repetitions", type=int, default=3)
    parser.add_argument("--local-parallelism", type=int, choices=(1, 2, 4), default=4)
    parser.add_argument("--local-delta-parallel-readers", type=int, choices=tuple(range(1, MAX_LOCAL_DELTA_READERS + 1)), default=1,
                        help=f"Opt-in bounded local Delta read-ahead concurrency for eligible direct aggregate scans (default: 1; max: {MAX_LOCAL_DELTA_READERS}).")
    parser.add_argument("--local-delta-parallel-aggregation", action="store_true",
                        help="Opt in to bounded parallel partial SUM aggregation for eligible direct local Delta scans.")
    parser.add_argument("--partial-round-robin", action="store_true",
                        help="Opt in to round-robin dispatch for local partial aggregates; experimental and recorded in the receipt.")
    parser.add_argument("--delta-batch-size", type=int, choices=DELTA_BATCH_SIZE_CHOICES, default=32_768,
                        help="Delta Parquet rows per batch (qualification-runner default: 32768; Engine runtime default: 8192); supports controlled 8K/16K/32K/64K comparisons.")
    parser.add_argument("--local-parquet-buffer-capacity", type=int,
                        choices=LOCAL_PARQUET_BUFFER_CAPACITY_CHOICES,
                        default=DEFAULT_LOCAL_PARQUET_BUFFER_CAPACITY,
                        help="Local Parquet read buffer per active reader in bytes (32768 default; 0 disables the extra BufReader for an exact-read comparison).")
    parser.add_argument("--local-parquet-mmap", action="store_true",
                        help="Opt in to Linux read-only memory mapping for immutable local Parquet files; not supported on other operating systems.")
    parser.add_argument("--late-materialisation", choices=("auto", "always", "never"), default="auto",
                        help="Parquet predicate execution mode (default: auto); use for controlled late-materialization comparisons.")
    parser.add_argument("--utf8-view", action="store_true",
                        help="Opt in to Arrow Utf8View decoding for Parquet text columns; experimental and recorded in the receipt.")
    parser.add_argument("--parquet-range-diagnostics", action="store_true",
                        help="Record selected Parquet byte ranges and gaps; diagnostic runs include instrumentation overhead.")
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    if args.warmups < 0 or args.repetitions < 1:
        parser.error("warmups must be nonnegative and repetitions must be positive")
    if args.all_fixture_queries and args.query_id:
        parser.error("choose either --all-fixture-queries or one or more --query-id values")
    try:
        if args.all_fixture_queries:
            args.query_id = [entry["id"] for entry in json.loads(args.fixture.read_text(encoding="utf-8"))["statements"]]
        report = run(args)
    except Exception as error:
        print(f"FAIL: {error}", file=sys.stderr)
        output = args.output.resolve()
        output.mkdir(parents=True, exist_ok=True)
        failure = {
            "finished_at_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
            "scope": "Local 504M qualification setup failed; no performance claim.",
            "setup_error": str(error),
            "delta_table": str(args.delta_table),
            "image": args.docker_image,
            "local_only": True,
        }
        progress_path = output / "report.json"
        if not progress_path.exists():
            atomic_write_json(progress_path, failure)
        return 1
    summary = report.get("summary", {})
    diagnostics_ok = (not summary.get("parquet_range_diagnostics_requested")
                      or summary.get("all_requested_range_diagnostics_passed") is True)
    return 0 if summary.get("all_exact_and_schema_passed") and diagnostics_ok else 1


if __name__ == "__main__":
    raise SystemExit(main())
