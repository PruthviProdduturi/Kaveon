"""Same-file exact-result checks and fixed-workload timings; Docker mode matches resource caps."""
import argparse
import contextlib
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timezone
import hashlib
import json
import os
import math
import platform
import re
from pathlib import Path
import secrets
import shutil
import statistics
import subprocess
import tempfile
import time
from urllib.parse import urljoin, urlsplit

QUERIES = {
    "filtered_sum": "SELECT COUNT(*), SUM(amount) FROM events WHERE amount > 500",
    "grouped_sum": "SELECT category, COUNT(*), SUM(amount) FROM events GROUP BY category ORDER BY category",
    "join": "SELECT COUNT(*), SUM(e.amount) FROM events e JOIN customers c ON e.customer_id=c.customer_id",
    "small_left_join": "SELECT COUNT(*), SUM(e.amount) FROM customers c JOIN events e ON c.customer_id=e.customer_id",
    "topn": "SELECT event_id, amount FROM events ORDER BY amount DESC, event_id LIMIT 20",
    "distinct": "SELECT COUNT(DISTINCT customer_id) FROM events",
}

EXTENDED_QUERIES = {
    **QUERIES,
    "unfiltered_count": "SELECT COUNT(*) FROM events",
    "arithmetic_projection": "SELECT event_id, amount * 2 + 1 AS adjusted FROM events WHERE event_id < 10000 ORDER BY event_id",
    "medium_groups": "SELECT customer_id % 1024 AS bucket, COUNT(*), SUM(amount) FROM events GROUP BY customer_id % 1024 ORDER BY bucket",
    "high_groups": "SELECT customer_id, COUNT(*), SUM(amount) FROM events GROUP BY customer_id ORDER BY customer_id",
    "multi_aggregate": "SELECT category, COUNT(*), SUM(amount), MIN(amount), MAX(amount), AVG(amount) FROM events GROUP BY category ORDER BY category",
    "selective_join": "SELECT COUNT(*), SUM(e.amount) FROM events e JOIN customers c ON e.customer_id=c.customer_id WHERE c.customer_id < 1000",
    "grouped_join": "SELECT e.category, COUNT(*), SUM(e.amount) FROM events e JOIN customers c ON e.customer_id=c.customer_id GROUP BY e.category ORDER BY e.category",
}

# The sparse dimension predicate selects a noncontiguous key set without a
# literal restriction on the joined customer key. Compare this query across
# immutable pre-filter and runtime-filter images using the same fixture.
RUNTIME_FILTER_JOIN_QUERIES = {
    "runtime_filter_join": (
        "SELECT COUNT(*) AS event_count, SUM(e.amount) AS amount_sum "
        "FROM runtime_filter_events e "
        "JOIN runtime_filter_customers c ON e.customer_id=c.customer_id "
        "WHERE c.segment=1"
    ),
}


def runtime_filter_join_fixture_spec(rows: int, customers: int) -> dict:
    """Return deterministic DuckDB generators and invariants for the join case."""
    if rows < 1 or customers < 1:
        raise ValueError("runtime-filter fixture rows and customers must be positive")
    customers = min(customers, rows)
    events_per_customer = math.ceil(rows / customers)
    return {
        "fact_sql": (
            f"SELECT i::BIGINT AS event_id, "
            f"CAST(FLOOR(i / {events_per_customer}) AS BIGINT) AS customer_id, "
            f"(i % 1000)::BIGINT AS amount FROM range({rows}) t(i)"
        ),
        "dimension_sql": (
            f"SELECT i::BIGINT AS customer_id, "
            f"CASE WHEN i % 997 = 0 THEN 1 ELSE 0 END::BIGINT AS segment "
            f"FROM range({customers}) t(i)"
        ),
        "fact_rows": rows,
        "dimension_rows": customers,
        "events_per_customer_max": events_per_customer,
        "selected_dimension_keys": ((customers - 1) // 997) + 1,
        "selected_dimension_predicate": "segment = 1 (customer_id modulo 997 equals zero)",
        "layout": "fact Parquet is ordered by customer_id in contiguous customer blocks",
        "join_key_literal_predicate": False,
    }


def local_hash_join_runtime_filter_env(mode: str = "on") -> str:
    """Map the qualification switch to the executor's explicit env setting."""
    if mode not in {"on", "off"}:
        raise ValueError("local HashJoin runtime filters must be 'on' or 'off'")
    return "true" if mode == "on" else "false"


def select_queries(
    suite: str,
    query_id: str | None = None,
    *,
    include_local_parquet_scan: bool = False,
    include_runtime_filter_join: bool = False,
) -> dict[str, str]:
    """Return the requested suite, optionally narrowed to one named case."""
    if suite == "diagnostic":
        queries = dict(QUERIES)
    elif suite == "extended":
        queries = dict(EXTENDED_QUERIES)
    else:
        raise ValueError(f"Unknown suite {suite!r}; expected 'diagnostic' or 'extended'.")
    if include_local_parquet_scan:
        queries["local_parquet_scan"] = (
            "SELECT COUNT(*), SUM(amount) FROM events_parquet WHERE amount > 500"
        )
    if include_runtime_filter_join:
        queries.update(RUNTIME_FILTER_JOIN_QUERIES)
    if query_id is None:
        return queries
    if query_id == "runtime_filter_join_pair" and include_runtime_filter_join:
        return dict(RUNTIME_FILTER_JOIN_QUERIES)
    if query_id not in queries:
        available = ", ".join(queries)
        raise ValueError(
            f"Unknown query id {query_id!r} for the {suite!r} suite. Available query ids: {available}"
        )
    return {query_id: queries[query_id]}


PLAN_EXCERPT_CHARS = 16_000


def bounded_plan_record(rows, *, engine, statement, max_chars=PLAN_EXCERPT_CHARS):
    """Summarize a complete EXPLAIN result while keeping reports bounded.

    The digest is over the complete normalized plan text. Only a capped prefix
    is retained in the report, alongside enough metadata to identify what was
    explained and whether that excerpt was truncated.
    """
    digest = hashlib.sha256()
    excerpt_parts = []
    characters = 0
    row_count = 0
    for row in rows:
        if isinstance(row, (list, tuple)):
            piece = "\t".join("NULL" if value is None else str(value) for value in row)
        else:
            piece = "NULL" if row is None else str(row)
        if row_count:
            digest.update(b"\n")
            if characters < max_chars:
                excerpt_parts.append("\n")
            characters += 1
        digest.update(piece.encode("utf-8"))
        if characters < max_chars:
            excerpt_parts.append(piece[:max_chars - characters])
        characters += len(piece)
        row_count += 1
    excerpt = "".join(excerpt_parts)
    return {
        "engine": engine,
        "statement": statement,
        "plan_sha256": digest.hexdigest(),
        "plan_characters": characters,
        "plan_rows": row_count,
        "excerpt": excerpt,
        "excerpt_truncated": characters > max_chars,
    }


def failed_plan_record(*, engine, statement, error, max_chars=PLAN_EXCERPT_CHARS):
    """Keep optional EXPLAIN failures visible without failing query qualification."""
    text = str(error)
    return {
        "engine": engine,
        "statement": statement,
        "error": text[:max_chars],
        "error_truncated": len(text) > max_chars,
    }


def capture_trino_plan(cursor, sql, *, max_chars=PLAN_EXCERPT_CHARS):
    statement = "EXPLAIN (TYPE DISTRIBUTED) " + sql
    try:
        rows = cursor.execute(statement).fetchall()
        return bounded_plan_record(rows, engine="trino", statement=statement, max_chars=max_chars)
    except Exception as error:  # diagnostic only; retain the benchmark result
        return failed_plan_record(engine="trino", statement=statement, error=error, max_chars=max_chars)


def capture_kaveon_plan(session, base, headers, sql, *, max_chars=PLAN_EXCERPT_CHARS):
    statement = "EXPLAIN (TYPE DISTRIBUTED) " + sql
    try:
        rows, _elapsed, _telemetry, _release_ms, _pages = execute_kaveon_paged(session, base, headers, statement)
        return bounded_plan_record(rows, engine="kaveon", statement=statement, max_chars=max_chars)
    except Exception as error:  # diagnostic only; retain the benchmark result
        return failed_plan_record(engine="kaveon", statement=statement, error=error, max_chars=max_chars)


def performance_gates(*, docker_image, workers, suite, rows, customers, warmups, repetitions,
                      query_id: str | None = None):
    """Keep comparisons within a shared 4-CPU/8-GiB aggregate budget."""
    single_node = workers == 0
    resource_matched = bool(docker_image)
    publication_workload = (
        single_node
        and suite == "extended"
        and query_id is None
        and rows >= 5_000_000
        and min(customers, rows) >= 100_000
        and warmups >= 5
        and repetitions >= 30
    )
    if workers and docker_image:
        limitation = (
            "Matched aggregate budget: Kaveon coordinator and workers split the same 4-CPU/8-GiB cap as the "
            "single-node Trino reference. Node topology differs, so the result compares this bounded deployment "
            "with Trino under the same aggregate resource ceiling."
        )
    elif workers:
        resource_matched = False
        limitation = "Distributed diagnostic only: native Kaveon resource limits are not capped to Trino's 4 CPUs/8 GiB."
    elif not docker_image:
        limitation = (
            "Diagnostic only: native Kaveon and containerized Trino have unequal resource limits; "
            "these timings cannot establish a relative performance score."
        )
    else:
        limitation = (
            "Single-node warm-cache workload; results apply only to these queries/data. "
            "Both services have 4 CPUs/8 GiB, but their internal memory policies differ."
        )
    return {
        "fair_performance_comparison": resource_matched,
        "publication_workload_gate": publication_workload,
        "limitation": limitation,
    }


def distributed_node_budget(workers):
    """Split the reference's aggregate CPU and memory cap across Kaveon nodes."""
    node_count = workers + 1
    if node_count <= 0:
        raise ValueError("Kaveon topology must include a coordinator")
    cpu_micros = 4_000_000 // node_count
    total_memory = 8 * 1024**3
    memory_per_node, remainder = divmod(total_memory, node_count)
    return [
        {
            "cpus": cpu_micros / 1_000_000,
            "nano_cpus": cpu_micros * 1_000,
            "memory_bytes": memory_per_node + (remainder if index == 0 else 0),
        }
        for index in range(node_count)
    ]


def rows_match(actual, expected):
    """Compare result rows without treating IEEE-754 reduction order as data loss.

    Integer, string, boolean, and null values remain exact. Floating-point
    aggregates use a tight relative/absolute tolerance because distributed
    partial aggregation can legally round at a different order than DuckDB.
    """
    if len(actual) != len(expected):
        return False
    for actual_row, expected_row in zip(actual, expected):
        if len(actual_row) != len(expected_row):
            return False
        for actual_value, expected_value in zip(actual_row, expected_row):
            if isinstance(actual_value, float) or isinstance(expected_value, float):
                if actual_value is None or expected_value is None:
                    if actual_value != expected_value:
                        return False
                elif not math.isclose(float(actual_value), float(expected_value), rel_tol=1e-12, abs_tol=1e-12):
                    return False
            elif actual_value != expected_value:
                return False
    return True


def rows_match_exact(actual, expected):
    """Compare engine results using exact scalar equality (no float tolerance)."""
    if len(actual) != len(expected):
        return False
    for actual_row, expected_row in zip(actual, expected):
        if len(actual_row) != len(expected_row):
            return False
        for actual_value, expected_value in zip(actual_row, expected_row):
            if type(actual_value) is not type(expected_value):
                return False
            if isinstance(actual_value, float) and isinstance(expected_value, float):
                if math.isnan(actual_value) and math.isnan(expected_value):
                    continue
            if actual_value != expected_value:
                return False
    return True


def correctness_preflight_order(case_index):
    """Alternate the untimed exact-comparison execution order by case."""
    return ("trino", "kaveon") if case_index % 2 == 0 else ("kaveon", "trino")


RESULT_SCHEMA_KEYS = ("name", "type", "typeSignature")


def normalize_result_schema(columns):
    """Validate and project the required Trino result-schema contract.

    Missing metadata is an error: a values-only comparison must never silently
    pass when a coordinator omits column names, types, or structured signatures.
    """
    if not isinstance(columns, list):
        raise AssertionError("result schema metadata is missing or is not a list")
    normalized = []
    for index, column in enumerate(columns):
        if not isinstance(column, dict):
            raise AssertionError(f"result column {index} metadata is not an object")
        missing = [key for key in RESULT_SCHEMA_KEYS if key not in column]
        if missing:
            raise AssertionError(f"result column {index} is missing schema fields: {', '.join(missing)}")
        extra = [key for key in column if key not in RESULT_SCHEMA_KEYS]
        if extra:
            raise AssertionError(f"result column {index} has unexpected schema fields: {', '.join(extra)}")
        if not isinstance(column["name"], str) or not isinstance(column["type"], str):
            raise AssertionError(f"result column {index} name/type must be strings")
        signature = column["typeSignature"]
        if (not isinstance(signature, dict)
                or not isinstance(signature.get("rawType"), str)
                or not isinstance(signature.get("arguments"), list)):
            raise AssertionError(f"result column {index} typeSignature must contain rawType and arguments")
        normalized.append({key: column[key] for key in RESULT_SCHEMA_KEYS})
    return normalized


def result_schemas_match(kaveon_columns, trino_columns):
    """Fail closed unless both coordinators expose identical complete schemas."""
    return normalize_result_schema(kaveon_columns) == normalize_result_schema(trino_columns)


def trino_result_schema(cursor):
    query = getattr(cursor, "_query", None)
    return normalize_result_schema(getattr(query, "columns", None))


def validated_trino_next_uri(base, query_id, next_uri):
    """Accept only same-origin Trino result pages for this statement."""
    if not isinstance(next_uri, str) or not next_uri:
        raise AssertionError("Trino response has an invalid nextUri")
    base_parts = urlsplit(base)
    target = urljoin(base.rstrip("/") + "/", next_uri)
    parts = urlsplit(target)
    if (
        parts.scheme != base_parts.scheme
        or parts.hostname != base_parts.hostname
        or parts.port != base_parts.port
        or parts.username is not None
        or parts.password is not None
        or parts.query
        or parts.fragment
    ):
        raise AssertionError("Trino nextUri must remain on the coordinator origin")
    prefix = f"/v1/trino/query/{query_id}/results/"
    page = parts.path.removeprefix(prefix) if parts.path.startswith(prefix) else ""
    if not page.isdigit():
        raise AssertionError("Trino nextUri must target this query's numeric result page")
    return target


SCAN_TELEMETRY_FIELDS = (
    "files_considered", "files_opened", "files_pruned_by_partition", "files_skipped",
    "decoded_batch_cache_hits", "decoded_batch_cache_misses",
    "decoded_batch_cache_evictions", "decoded_batch_cache_singleflight_waits",
    "row_groups_considered", "row_groups_selected", "row_groups_read",
    "row_groups_pruned", "row_groups_pruned_by_bloom", "bloom_filters_read",
    "bloom_filter_bytes_read", "rows_selected", "rows_emitted", "batches_emitted",
    "compressed_bytes_selected", "compressed_bytes_read", "remote_bytes_read",
    "local_bytes_read", "row_filter_rows_examined", "row_filter_rows_admitted",
    "late_filter_batches", "late_filter_predicate_cpu_ns",
    "late_filter_materialize_cpu_ns", "decoder_filter_batches",
    "decoder_filter_predicate_cpu_ns",
    "runtime_filters_applied", "runtime_filter_values", "snapshot_ns", "footer_ns",
    "read_ns", "parquet_next_calls", "parquet_next_ns", "local_file_read_calls",
    "parquet_next_cpu_ns", "local_file_read_ns", "local_file_read_cpu_ns",
    "local_file_range_reads", "local_file_range_read_ns",
    "local_file_read_size_buckets",
    "local_parquet_range_count", "local_parquet_range_delivered_bytes",
    "local_parquet_range_union_bytes", "local_parquet_range_gap_count",
    "local_parquet_range_gap_bytes", "local_parquet_range_max_gap_bytes",
    "local_parquet_range_gaps_le_4k", "local_parquet_range_gaps_le_16k",
    "local_parquet_range_gaps_le_64k", "local_parquet_range_gaps_le_256k",
    "local_parquet_range_gaps_le_1m", "local_parquet_range_diagnostics_enabled",
    "local_parquet_ranges_truncated", "parquet_next_residual_ns",
    "metadata_ns", "storage_read_ns", "decode_ns", "first_batch_ns",
    "lanes", "lane_rows_min", "lane_rows_max", "lane_read_ns_min", "lane_read_ns_max",
    "max_concurrent_reader_calls",
)


def _bounded_scan_summary(scan):
    if not isinstance(scan, dict):
        return None
    return {key: scan[key] for key in SCAN_TELEMETRY_FIELDS if key in scan}


def bounded_query_telemetry(history, *, max_stages=32, max_tasks=128, max_scans=32):
    """Keep a small diagnostic sample of query history without dumping plans."""
    if not isinstance(history, dict):
        return {"stages": [], "tasks": [], "scans": [], "error": "query history was not an object"}

    execution = history.get("execution") or {}
    timings = history.get("timings") or {}
    telemetry = {}
    for key in ("planning_us", "execution_us", "result_serialization_us", "elapsed_ms"):
        value = history.get(key)
        if value is None:
            value = timings.get(key)
        if value is None:
            value = execution.get(key)
        if value is not None:
            telemetry[key] = value

    stages = [stage for stage in (history.get("stages") or []) if isinstance(stage, dict)]
    telemetry["stage_count"] = len(stages)
    telemetry["stages"] = [
        {
            key: stage.get(key)
            for key in ("stage_id", "operator", "state", "task_count", "elapsed_us", "final_output_rows")
            if stage.get(key) is not None
        }
        for stage in stages[:max_stages]
    ]
    tasks = []
    task_count = 0
    for stage in stages:
        for task in (stage.get("tasks") or []):
            if not isinstance(task, dict):
                continue
            task_count += 1
            if len(tasks) < max_tasks:
                tasks.append({
                    key: value
                    for key, value in {
                        "stage_id": stage.get("stage_id"),
                        "task_id": task.get("task_id"),
                        "node_id": task.get("node_id"),
                        "elapsed_us": task.get("elapsed_us"),
                        "output_rows": task.get("output_rows"),
                        "output_bytes": task.get("output_bytes"),
                        "execution": task.get("execution"),
                        "scan": _bounded_scan_summary(task.get("scan")),
                    }.items()
                    if value is not None
                })
    telemetry["tasks"] = tasks
    telemetry["task_count"] = task_count
    telemetry["stages_truncated"] = max(0, len(stages) - max_stages)
    telemetry["tasks_truncated"] = max(0, task_count - max_tasks)
    scans = [
        summary for scan in (history.get("scans") or [])
        if (summary := _bounded_scan_summary(scan)) is not None
    ]
    telemetry["scan_count"] = len(scans)
    telemetry["scans"] = scans[:max_scans]
    telemetry["scans_truncated"] = max(0, len(scans) - max_scans)
    if execution.get("mode") is not None:
        telemetry["execution_mode"] = execution["mode"]
    if execution.get("detail") is not None:
        telemetry["execution_detail"] = execution["detail"]
    return telemetry


def execute_kaveon_paged(session, base, headers, sql, *, capture_telemetry=False, capture_columns=False):
    """Run via Kaveon's Trino protocol, retrieve every page, inspect, release.

    Client query timing ends when the final result page arrives, matching the
    Trino DB-API fetch boundary. The Kaveon-only result-state DELETE and
    diagnostic history request are excluded; cleanup latency is returned
    separately so it remains visible in the report.
    """
    started = time.perf_counter()
    query_id = None
    released = False
    try:
        response = session.post(
            base + "/v1/trino/statement",
            headers={**headers, "Content-Type": "text/plain; charset=utf-8"},
            data=sql,
            timeout=120,
        )
        result = response.json()
        query_id = result.get("id")
        if not response.ok:
            raise AssertionError(f"HTTP {response.status_code}: {result}")
        stats = result.get("stats") or {}
        if result.get("error") or stats.get("state") in {"FAILED", "CANCELED"}:
            raise AssertionError(str(result))
        if not query_id:
            raise AssertionError("Kaveon Trino response has no query id")

        columns = result.get("columns")
        if capture_columns:
            normalize_result_schema(columns)
        actual = result.get("data") or []
        result_pages_fetched = 0
        next_uri = result.get("nextUri")
        terminal_state = stats.get("state")
        seen_pages = set()
        while next_uri:
            page_url = validated_trino_next_uri(base, query_id, next_uri)
            if page_url in seen_pages:
                raise AssertionError("Trino response repeated a result-page nextUri")
            seen_pages.add(page_url)
            page_response = session.get(page_url, headers=headers, timeout=30)
            page_response.raise_for_status()
            page = page_response.json()
            result_pages_fetched += 1
            page_stats = page.get("stats") or {}
            terminal_state = page_stats.get("state", terminal_state)
            if page.get("error") or page_stats.get("state") in {"FAILED", "CANCELED"}:
                raise AssertionError(str(page))
            if page.get("id") not in (None, query_id):
                raise AssertionError("Trino result page belongs to a different query")
            page_columns = page.get("columns")
            if columns is None and page_columns is not None:
                columns = page_columns
            if capture_columns and "columns" in page:
                if normalize_result_schema(page["columns"]) != normalize_result_schema(columns):
                    raise AssertionError("Kaveon Trino result schema changed between result pages")
            actual.extend(page.get("data") or [])
            next_uri = page.get("nextUri")
        # The last page is authoritative when the initial response was queued
        # or running; a response with no follow-up page must be terminal.
        if terminal_state not in (None, "FINISHED"):
            raise AssertionError(f"Trino statement ended without a result page: {terminal_state}")

        # Stop the benchmark clock while reading diagnostics. History must be
        # fetched before DELETE because release can remove the query record.
        elapsed_before_history = time.perf_counter() - started
        telemetry = None
        if capture_telemetry:
            try:
                history_response = session.get(base + "/v1/query/" + query_id, headers=headers, timeout=5)
                history_response.raise_for_status()
                telemetry = bounded_query_telemetry(history_response.json())
            except Exception as error:  # telemetry is diagnostic, not query correctness
                telemetry = {"error": str(error), "stages": [], "tasks": []}

        release_started = time.perf_counter()
        release_response = session.delete(base + "/v1/query/" + query_id, headers=headers, timeout=30)
        release_response.raise_for_status()
        released = True
        release_ms = (time.perf_counter() - release_started) * 1000
        elapsed_ms = elapsed_before_history * 1000
        if capture_columns:
            return actual, elapsed_ms, telemetry, columns, release_ms, result_pages_fetched
        return actual, elapsed_ms, telemetry, release_ms, result_pages_fetched
    finally:
        if query_id and not released:
            # Ensure failures during page retrieval or history capture do not
            # leave retained replay state behind. Preserve the original error.
            with contextlib.suppress(Exception):
                cleanup = session.delete(base + "/v1/query/" + query_id, headers=headers, timeout=30)
                cleanup.raise_for_status()


def bootstrap_kaveon_fixture(
    session,
    base,
    headers,
    *,
    include_local_parquet_scan=False,
    include_runtime_filter_join=False,
):
    """Register the same Delta fixture before Trino-wire qualification."""
    statements = (
        "CREATE CATALOG IF NOT EXISTS Kaveon WITH (storage = 'local', base_path = '/data')",
        "CREATE SCHEMA IF NOT EXISTS Kaveon.default",
        "CREATE TABLE IF NOT EXISTS Kaveon.default.events WITH (location = 'events', format = 'delta')",
        "CREATE TABLE IF NOT EXISTS Kaveon.default.customers WITH (location = 'customers', format = 'delta')",
    )
    if include_local_parquet_scan:
        statements += (
            "CREATE TABLE IF NOT EXISTS Kaveon.default.events_parquet "
            "WITH (location = 'events_parquet/data.parquet', format = 'parquet')",
        )
    if include_runtime_filter_join:
        statements += (
            "CREATE TABLE IF NOT EXISTS Kaveon.default.runtime_filter_events "
            "WITH (location = 'runtime_filter_events', format = 'delta')",
            "CREATE TABLE IF NOT EXISTS Kaveon.default.runtime_filter_customers "
            "WITH (location = 'runtime_filter_customers', format = 'delta')",
        )
    for sql in statements:
        response = session.post(
            base + "/v1/statement",
            headers={**headers, "Content-Type": "application/json"},
            json={"query": sql, "result_delivery": "paged", "settings": {"result_cache": False}},
            timeout=120,
        )
        try:
            payload = response.json()
        except Exception as error:
            raise AssertionError(f"Kaveon fixture bootstrap returned invalid JSON for {sql!r}") from error
        query_id = payload.get("id") if isinstance(payload, dict) else None
        try:
            if not response.ok or payload.get("error") or payload.get("state") != "FINISHED":
                raise AssertionError(f"Kaveon fixture bootstrap failed (HTTP {response.status_code}): {payload}")
        finally:
            if query_id:
                with contextlib.suppress(Exception):
                    session.delete(base + "/v1/query/" + query_id, headers=headers, timeout=10)


def workspace_provenance():
    """Record source state at invocation, without pretending it proves image provenance."""
    root = Path(__file__).resolve().parents[2]
    names = subprocess.check_output(
        ["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard", "--", "engine"],
        cwd=root,
    ).decode().split("\0")
    hashes = {name: hashlib.sha256((root / name).read_bytes()).hexdigest()
              for name in sorted(set(names)) if name and (root / name).is_file()}
    return {"commit": subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=root, text=True).strip(),
            "engine_source_files": hashes,
            "engine_source_manifest_sha256": hashlib.sha256(json.dumps(hashes, sort_keys=True).encode()).hexdigest(),
            "limitation": "Invocation workspace snapshot only; image ID identifies the executed build, but its source correspondence is not independently established."}


def resource_limits(container):
    config = container["HostConfig"]
    return {key: config.get(key) for key in ["NanoCpus", "Memory", "MemorySwap", "CpusetCpus", "CpuQuota", "CpuPeriod"]}


def hardware_details():
    if os.name != "nt":
        return {"limitation": "Supply storage-device and exact CPU model details when publishing from this platform."}
    drive = Path(__file__).resolve().drive[:1]
    if not drive.isalpha():
        return {"limitation": "Workspace is not on a local Windows drive."}
    script = "@{processors=@(Get-CimInstance Win32_Processor | Select-Object Name,NumberOfCores,NumberOfLogicalProcessors); storage=@(Get-Partition -DriveLetter " + drive + " | Get-Disk | Select-Object FriendlyName,BusType,Size)} | ConvertTo-Json -Depth 4"
    try:
        return json.loads(subprocess.check_output(["powershell", "-NoProfile", "-Command", script], text=True, timeout=30))
    except (subprocess.SubprocessError, json.JSONDecodeError) as error:
        return {"limitation": f"Hardware inspection failed: {type(error).__name__}"}


def redact_config(text):
    return "\n".join(line.split("=", 1)[0] + "=<redacted>" if "=" in line and re.search(r"password|secret|token|credential|access.?key", line.split("=", 1)[0], re.I) else line for line in text.splitlines())


def main():
    # Keep the workload contract importable by the fail-closed claim evaluator
    # without requiring benchmark-only native dependencies during collection.
    global duckdb, pa, pq, requests, psutil, trino, free_port, wait_for
    import duckdb
    import pyarrow as pa
    import pyarrow.parquet as pq
    import requests
    import psutil
    import trino
    from smoke import free_port, wait_for

    parser = argparse.ArgumentParser(description=__doc__)
    runner = parser.add_mutually_exclusive_group(required=True)
    runner.add_argument("--server-bin", type=Path)
    runner.add_argument("--docker-image", help="Release image to run within Trino's aggregate 4 CPU/8 GiB budget")
    parser.add_argument("--rows", type=int, default=100_000)
    parser.add_argument("--dataset-run", help="reuse an existing run_<12 lowercase hex> fixture for exact before/after comparisons")
    parser.add_argument("--repetitions", type=int, default=3)
    parser.add_argument("--warmups", type=int, default=5)
    parser.add_argument("--customers", type=int, default=10_000)
    parser.add_argument("--suite", choices=["diagnostic", "extended"], default="diagnostic")
    parser.add_argument(
        "--query-id",
        help="run one named case, or runtime_filter_join_pair with --include-runtime-filter-join",
    )
    parser.add_argument(
        "--capture-plans", action="store_true",
        help="capture bounded Trino and Kaveon distributed EXPLAIN plans outside timed query runs",
    )
    parser.add_argument("--local-parallelism", type=int, choices=[1, 2, 4], default=1)
    parser.add_argument(
        "--local-delta-readers",
        type=int,
        choices=[1, 2, 4],
        default=1,
        help="bounded concurrent readers for coordinator-local Delta scans",
    )
    parser.add_argument(
        "--local-hash-join-runtime-filters",
        choices=("on", "off"),
        default="on",
        help="local INNER HashJoin build-key filter switch; defaults to the product behavior",
    )
    parser.add_argument(
        "--local-parquet-scan-readers",
        type=int,
        choices=[1, 2, 4],
        default=1,
        help="opt-in local Parquet row-group decode readers; 1 keeps the serial scan path",
    )
    parser.add_argument(
        "--scan-cpu-timing",
        action="store_true",
        help="enable Linux per-thread CPU timing for Parquet scan and file-read diagnostics",
    )
    parser.add_argument(
        "--delta-batch-size",
        type=int,
        choices=[8_192, 16_384, 32_768, 65_536],
        default=8_192,
        help="rows per Delta Parquet batch for controlled scan comparisons",
    )
    parser.add_argument(
        "--include-local-parquet-scan",
        action="store_true",
        help="add an exact-result case over the fixture's single Parquet file to exercise row-group readers",
    )
    parser.add_argument(
        "--include-runtime-filter-join",
        action="store_true",
        help="add an isolated sorted Delta dimension-join fixture for runtime-filter image comparison",
    )
    parser.add_argument("--throughput-rounds", type=int, default=0, help="Mixed-workload rounds per engine; zero skips throughput")
    parser.add_argument("--throughput-repeats", type=int, default=10, help="Executions of every query per finite-batch throughput round")
    parser.add_argument("--concurrency", type=int, choices=[1, 2, 4], default=4)
    parser.add_argument("--workers", type=int, choices=[0, 2, 5], default=0)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    try:
        queries = select_queries(
            args.suite,
            args.query_id,
            include_local_parquet_scan=args.include_local_parquet_scan,
            include_runtime_filter_join=args.include_runtime_filter_join,
        )
    except ValueError as error:
        parser.error(str(error))
    if args.local_parquet_scan_readers > 1 and not args.include_local_parquet_scan:
        parser.error("local-parquet-scan-readers above 1 requires --include-local-parquet-scan")
    if args.query_id in RUNTIME_FILTER_JOIN_QUERIES and not args.include_runtime_filter_join:
        parser.error("runtime-filter join cases require --include-runtime-filter-join")
    corpus_sha256 = hashlib.sha256(json.dumps(queries, sort_keys=True, separators=(",", ":")).encode()).hexdigest()
    if args.warmups < 1 or args.customers < 1:
        parser.error("warmups and customers must be positive")
    if args.rows < 1 or args.repetitions < 1 or args.throughput_rounds < 0 or args.throughput_repeats < 1:
        parser.error("rows, repetitions and throughput repeats must be positive; throughput rounds must be nonnegative")
    binary = args.server_bin.resolve(strict=True) if args.server_bin else None
    args.output.mkdir(parents=True, exist_ok=True)
    node_budgets = distributed_node_budget(args.workers) if args.docker_image else []
    default_query_memory_bytes = 1024**3 if args.throughput_rounds else 4 * 1024**3
    if node_budgets:
        node_memory = node_budgets[0]["memory_bytes"]
        query_memory_bytes = min(default_query_memory_bytes, node_memory * 3 // 4)
        admission_memory_bytes = node_memory * 9 // 10
    else:
        query_memory_bytes = default_query_memory_bytes
        admission_memory_bytes = 6 * 1024**3
    gates = performance_gates(
        docker_image=args.docker_image,
        workers=args.workers,
        suite=args.suite,
        query_id=args.query_id,
        rows=args.rows,
        customers=args.customers,
        warmups=args.warmups,
        repetitions=args.repetitions,
    )
    if binary:
        frozen_binary = args.output.resolve() / ("qualified-" + binary.name)
        shutil.copy2(binary, frozen_binary)
        binary = frozen_binary
    # This location is mounted read-only into the qualification Trino service.
    lake = Path(__file__).resolve().parents[2] / "tmp" / "qualification-lake"
    if args.dataset_run and not re.fullmatch(r"run_[0-9a-f]{12}", args.dataset_run):
        parser.error("dataset-run must be a generated run_<12 lowercase hex> identifier")
    run = args.dataset_run or "run_" + secrets.token_hex(6)
    # The dataset run is intentionally stable for matched comparisons; Docker
    # resource names must instead be unique per invocation so a stale network
    # or interrupted container from an earlier attempt cannot block reruns.
    invocation = secrets.token_hex(4)
    data = lake / run
    if args.dataset_run:
        if not data.is_dir():
            parser.error(f"dataset run does not exist under the qualification lake: {run}")
        for name, expected_rows in (("events", args.rows), ("customers", min(args.customers, args.rows))):
            file = data / name / "data.parquet"
            log = data / name / "_delta_log" / "00000000000000000000.json"
            if not file.is_file() or not log.is_file():
                parser.error(f"dataset run is missing the Delta Parquet fixture for {name}")
            if pq.read_metadata(file).num_rows != expected_rows:
                parser.error(f"dataset-run {name} row count differs from the requested fixture size")
        if args.include_runtime_filter_join:
            for name, expected_rows in (
                ("runtime_filter_events", args.rows),
                ("runtime_filter_customers", min(args.customers, args.rows)),
            ):
                file = data / name / "data.parquet"
                log = data / name / "_delta_log" / "00000000000000000000.json"
                if not file.is_file() or not log.is_file():
                    parser.error(f"dataset run is missing the runtime-filter Delta fixture for {name}")
                if pq.read_metadata(file).num_rows != expected_rows:
                    parser.error(f"dataset-run {name} row count differs from the requested fixture size")
    else:
        data.mkdir(parents=True)
    report = {"same_file_correctness": True,
              "fair_performance_comparison": gates["fair_performance_comparison"],
              "limitation": gates["limitation"],
              "latency_timing_contract": {
                  "query_latency": "Fresh submission through receipt of the final result page; includes client-visible result paging.",
                  "excluded_from_query_latency": "Kaveon's post-query history lookup and explicit result-state DELETE.",
                  "cleanup": "Kaveon result-state DELETE latency is recorded separately per measured execution. Finite-batch throughput still includes that DELETE and is labeled client lifecycle throughput, not engine-only throughput.",
              },
              "correctness_comparison": "DuckDB reference checks retain a 1e-12 float tolerance; Kaveon-vs-Trino values are compared exactly in an untimed preflight",
              "correctness_preflight": {"executions_per_engine_per_case": 1,
                                        "timing_included": False,
                                        "order_policy": "alternates Trino-first and Kaveon-first by query case index",
                                        "purpose": "strict direct result comparison; these executions may warm caches before requested warmups"},
              "result_schema_gate": {"enabled": True, "fields": list(RESULT_SCHEMA_KEYS), "comparison": "exact ordered schema equality; missing required metadata fails closed"},
              "workers": args.workers, "local_parallelism": args.local_parallelism,
              "local_delta_readers": args.local_delta_readers,
              "local_hash_join_runtime_filters": args.local_hash_join_runtime_filters,
              "local_parquet_scan_readers": args.local_parquet_scan_readers,
              "scan_cpu_timing": args.scan_cpu_timing,
              "delta_batch_size": args.delta_batch_size,
              "local_parquet_scan_case_enabled": args.include_local_parquet_scan,
              "rows": args.rows, "run": run, "cases": [],
              "plan_capture": {"enabled": args.capture_plans,
                               "explain_type": "DISTRIBUTED",
                               "max_excerpt_characters": PLAN_EXCERPT_CHARS,
                               "timing": "captured once per query before its warmup/measured loop; excluded from query timings"},
              "suite": args.suite, "warmups_per_query": args.warmups,
              "query_selection": {"query_id": args.query_id},
              "query_corpus": {"names": list(queries), "sha256": corpus_sha256},
              "cache_policy": {"primary": "warm", "warmup_executions_per_query": args.warmups,
                               "additional_correctness_preflight_executions_per_query": {"trino": 1, "kaveon": 1},
                               "cold_cache": "excluded_from_primary_and_must_be_run_as_a_separate_matched experiment",
                               "reason": "portable user-space cache eviction cannot prove equivalent OS, filesystem, JVM and Engine cache state"},
              "customers": min(args.customers, args.rows),
              "publication_workload_gate": gates["publication_workload_gate"],
              "kaveon_query_memory_bytes": query_memory_bytes if args.docker_image else None,
              "kaveon_admission_memory_bytes": admission_memory_bytes if args.docker_image else None,
              "started_at": datetime.now(timezone.utc).isoformat(),
              "host": {"os": platform.platform(), "processor": platform.processor(), "logical_cpus": psutil.cpu_count(), "physical_cores": psutil.cpu_count(logical=False), "ram_bytes": psutil.virtual_memory().total},
              "hardware_details": hardware_details(),
              "dataset": {"generator_version": 1, "compression": "snappy", "row_group_rows": 16384, "file_count": 2,
                          "reused_run": args.dataset_run},
              "harness_sha256": hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),
              "workspace_at_invocation": workspace_provenance(),
              "binary_sha256": hashlib.sha256(binary.read_bytes()).hexdigest() if binary else None,
              "commit": subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip()}
    if args.docker_image:
        report["docker_image"] = json.loads(subprocess.check_output(["docker", "image", "inspect", args.docker_image], text=True))[0]["Id"]
        reference = json.loads(subprocess.check_output(["docker", "inspect", "kaveon-qualification-trino-1"], text=True))[0]
        if reference["HostConfig"]["NanoCpus"] != 4_000_000_000 or reference["HostConfig"]["Memory"] != 8 * 1024**3:
            raise RuntimeError("Trino resource limits differ from the required 4 CPUs/8 GiB")
        bindings = reference["NetworkSettings"]["Ports"].get("8080/tcp") or []
        if not reference["State"]["Running"] or not any(binding["HostPort"] == "18080" for binding in bindings):
            raise RuntimeError("The inspected Trino container is not the running reference on port 18080")
        report["trino_runtime_limits"] = resource_limits(reference)
        report["trino_configuration"] = {name: redact_config(subprocess.check_output(["docker", "exec", reference["Id"], "cat", "/etc/trino/" + name], text=True)) for name in ["config.properties", "node.properties", "jvm.config", "catalog/lake.properties"]}
        report.update(resources={"cpus":4,"memory_bytes":8*1024**3}, trino_image=reference["Image"])
        aggregate_nano_cpus = sum(budget["nano_cpus"] for budget in node_budgets)
        aggregate_memory_bytes = sum(budget["memory_bytes"] for budget in node_budgets)
        performance_comparable = (
            abs(aggregate_nano_cpus - 4_000_000_000) <= (args.workers + 1) * 1_000
            and aggregate_memory_bytes == 8 * 1024**3
        )
        report["resource_topology"] = {
            "trino_nodes": 1,
            "trino_cpus": 4,
            "trino_memory_bytes": 8 * 1024**3,
            "kaveon_nodes": args.workers + 1,
            "kaveon_node_budgets": node_budgets,
            "kaveon_aggregate_cpus": aggregate_nano_cpus / 1_000_000_000,
            "kaveon_aggregate_memory_bytes": aggregate_memory_bytes,
            "performance_comparable": performance_comparable,
        }
        if not performance_comparable:
            raise RuntimeError("Kaveon aggregate CPU/memory caps do not match the Trino reference budget")
    with contextlib.ExitStack() as stack:
        db = stack.enter_context(duckdb.connect())
        customers = min(args.customers, args.rows)
        if args.dataset_run:
            tables = {name: pq.read_table(data / name / "data.parquet") for name in ("events", "customers")}
            if args.include_runtime_filter_join:
                tables.update({
                    name: pq.read_table(data / name / "data.parquet")
                    for name in ("runtime_filter_events", "runtime_filter_customers")
                })
        else:
            tables = {
                "events": db.execute(f"SELECT i::BIGINT AS event_id, (i % {customers})::BIGINT AS customer_id, (i % 17)::BIGINT AS category, (i % 1000)::BIGINT AS amount FROM range({args.rows}) t(i)").to_arrow_table(),
                "customers": db.execute(f"SELECT i::BIGINT AS customer_id FROM range({customers}) t(i)").to_arrow_table(),
            }
            if args.include_runtime_filter_join:
                fixture_spec = runtime_filter_join_fixture_spec(args.rows, customers)
                tables.update({
                    "runtime_filter_events": db.execute(
                        fixture_spec["fact_sql"]
                    ).to_arrow_table(),
                    "runtime_filter_customers": db.execute(
                        fixture_spec["dimension_sql"]
                    ).to_arrow_table(),
                })
        if args.include_runtime_filter_join:
            report["dataset"]["runtime_filter_join_fixture"] = {
                key: value
                for key, value in runtime_filter_join_fixture_spec(args.rows, customers).items()
                if not key.endswith("_sql")
            }
        connection = trino.dbapi.connect(host="127.0.0.1", port=18080, user="qualification", catalog="lake", schema=run, request_timeout=120)
        stack.callback(connection.close)
        cursor = connection.cursor()
        if args.dataset_run:
            cursor.execute(f"DROP SCHEMA IF EXISTS lake.{run} CASCADE").fetchall()
        cursor.execute(f"CREATE SCHEMA lake.{run}").fetchall()
        report["versions"] = {"trino": cursor.execute("SELECT version()").fetchone()[0], "duckdb": duckdb.__version__, "pyarrow": pa.__version__}
        report["trino_active_nodes"] = cursor.execute("SELECT COUNT(*) FROM system.runtime.nodes WHERE state = 'active'").fetchone()[0]
        if args.docker_image and report["trino_active_nodes"] != 1:
            raise RuntimeError("Matched single-node comparison requires exactly one active Trino node")
        report["files"] = {}
        for name, table in tables.items():
            folder = data / name
            file = folder / "data.parquet"
            if not args.dataset_run:
                (folder / "_delta_log").mkdir(parents=True)
                pq.write_table(table, file, compression="snappy", row_group_size=16_384)
                schema = {"type": "struct", "fields": [{"name": field.name, "type": "long", "nullable": True, "metadata": {}} for field in table.schema]}
                actions = [{"protocol": {"minReaderVersion": 1, "minWriterVersion": 2}},
                           {"metaData": {"id": secrets.token_hex(16), "format": {"provider": "parquet", "options": {}}, "schemaString": json.dumps(schema), "partitionColumns": [], "configuration": {}}},
                           {"add": {"path": "data.parquet", "partitionValues": {}, "size": file.stat().st_size, "modificationTime": 0, "dataChange": True}}]
                (folder / "_delta_log" / "00000000000000000000.json").write_text("\n".join(json.dumps(action) for action in actions), encoding="utf-8")
            report["files"][name] = {"path": str(file), "sha256": hashlib.sha256(file.read_bytes()).hexdigest(), "bytes": file.stat().st_size}
            db.execute(f"CREATE VIEW {name} AS SELECT * FROM read_parquet('{file.as_posix()}')")
            columns = ", ".join(f"{field.name} BIGINT" for field in table.schema)
            cursor.execute(f"CREATE TABLE lake.{run}.{name} ({columns}) WITH (format='PARQUET', external_location='local:///qualification-lake/{run}/{name}')").fetchall()
        if args.include_local_parquet_scan:
            scan_dir = data / "events_parquet"
            scan_dir.mkdir(exist_ok=True)
            scan_file = scan_dir / "data.parquet"
            if scan_file.exists():
                scan_file.unlink()
            shutil.copy2(data / "events" / "data.parquet", scan_file)
            events_schema = ", ".join(f"{field.name} BIGINT" for field in tables["events"].schema)
            cursor.execute(
                f"CREATE TABLE lake.{run}.events_parquet ({events_schema}) "
                f"WITH (format='PARQUET', external_location='local:///qualification-lake/{run}/events_parquet')"
            ).fetchall()
            db.execute("CREATE VIEW events_parquet AS SELECT * FROM events")
        work = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="kaveon-same-files-")))
        (work / "catalogs").mkdir()
        base_port = free_port()
        base = f"http://127.0.0.1:{base_port}"
        token, exchange_token = secrets.token_urlsafe(32), secrets.token_urlsafe(32)
        # Current catalog access keeps the product catalog identity explicit;
        # without a durable KaveonDB authority in this disposable fixture,
        # qualify as an administrator so visibility is not mistaken for an
        # execution or correctness failure.
        headers = {
            "Authorization": "Bearer " + token,
            "X-Trino-User": "qualification",
            "X-Trino-Source": "same-files-qualification",
            "X-Trino-Catalog": "Kaveon",
            "X-Trino-Schema": "default",
            "X-Trino-Session": "result_cache=false",
        }
        processes = []
        docker_network = None
        if args.docker_image:
            docker_network = "kaveon-benchmark-net-" + run + "-" + invocation
            subprocess.check_call(["docker", "network", "create", docker_network], stdout=subprocess.DEVNULL)
            stack.callback(lambda name=docker_network: subprocess.run(
                ["docker", "network", "rm", name], stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL, check=False))

        def stop(process):
            if process.poll() is None:
                process.terminate()
                try:
                    process.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait(timeout=10)

        for index in range(args.workers + 1):
            port = base_port if index == 0 else free_port()
            container_name = "kaveon-benchmark-" + run + "-" + invocation + "-" + str(index)
            coordinator_name = "kaveon-benchmark-" + run + "-" + invocation + "-0"
            env = {key: value for key, value in os.environ.items() if not key.startswith("KAVEON_")}
            env.update({"KAVEON_NODE_ID": f"same-files-{index}", "KAVEON_ENVIRONMENT": "qualification",
                        "KAVEON_COORDINATOR": str(index == 0).lower(), "KAVEON_HTTP_PORT": str(port),
                        "KAVEON_DISCOVERY_URI": base, "KAVEON_ADVERTISED_URI": f"http://127.0.0.1:{port}",
                        "KAVEON_DATA_DIR": str(data), "KAVEON_CATALOG_DIR": str(work / "catalogs"),
                        "KAVEON_CATALOG_DATABASE_PATH": str(work / f"catalog-{index}.db"),
                        "KAVEON_EXCHANGE_TOKEN": exchange_token,
                        "KAVEON_LOCAL_PARALLELISM": str(args.local_parallelism),
                        "KAVEON_LOCAL_DELTA_PARALLEL_READERS": str(args.local_delta_readers),
                        "KAVEON_LOCAL_HASH_JOIN_RUNTIME_FILTERS": local_hash_join_runtime_filter_env(
                            args.local_hash_join_runtime_filters
                        ),
                        "KAVEON_LOCAL_PARQUET_SCAN_READERS": str(args.local_parquet_scan_readers),
                        "KAVEON_SCAN_CPU_TIMING": str(args.scan_cpu_timing).lower(),
                        "KAVEON_DELTA_BATCH_SIZE": str(args.delta_batch_size),
                        "KAVEON_SECURITY_JSON": json.dumps({"principals": [{"token": token, "principal": "qualification", "role": "admin"}]})})
            log = stack.enter_context((args.output / f"node-{index}.log").open("w"))
            if args.docker_image:
                env["KAVEON_DISCOVERY_URI"] = f"http://{coordinator_name}:8080"
                env["KAVEON_ADVERTISED_URI"] = f"http://{container_name}:8080"
                container_env = {key: value for key, value in env.items() if key.startswith("KAVEON_")}
                container_env.update(KAVEON_HTTP_PORT="8080", KAVEON_BIND_HOST="0.0.0.0", KAVEON_INSECURE_DEVELOPMENT="true", KAVEON_DATA_DIR="/data", KAVEON_CATALOG_DIR="/tmp/catalogs", KAVEON_CATALOG_DATABASE_PATH="/tmp/catalog.db", KAVEON_QUERY_MEMORY_LIMIT_BYTES=str(query_memory_bytes), KAVEON_MEMORY_ADMISSION_LIMIT_BYTES=str(admission_memory_bytes), KAVEON_TRINO_PUBLIC_ORIGIN=base)
                report["kaveon_configuration"] = {key: "<redacted>" if key in {"KAVEON_SECURITY_JSON", "KAVEON_EXCHANGE_TOKEN"} else value for key, value in container_env.items()}
                report["kaveon_configuration"]["security_policy"] = {"principal": "qualification", "role": "admin", "random_per_run_tokens": True}
                budget = node_budgets[index]
                command = ["docker", "run", "--rm", "--name", container_name, "--network", docker_network, "--cpus", f"{budget['cpus']:.6f}", "--memory", f"{budget['memory_bytes']}b", "-p", f"127.0.0.1:{port}:8080", "--mount", f"type=bind,source={data},target=/data,readonly"]
                for key, value in container_env.items():
                    command.extend(["-e", f"{key}={value}"])
                command.append(report["docker_image"])
            else:
                command = [str(binary), str(work / "absent.toml")]
            process = subprocess.Popen(command, cwd=work, env=env, stdout=log, stderr=subprocess.STDOUT, creationflags=subprocess.CREATE_NO_WINDOW if os.name == "nt" else 0)
            processes.append(process)
            stack.callback(stop, process)
            if args.docker_image:
                stack.callback(lambda name=container_name: subprocess.run(["docker", "rm", "-f", name], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=False))
            wait_for(lambda: requests.get(f"http://127.0.0.1:{port}/health", timeout=2).ok, processes, timeout=90)
            if args.docker_image:
                running = json.loads(subprocess.check_output(["docker", "inspect", container_name], text=True))[0]
                report["kaveon_runtime_limits"] = resource_limits(running)
                budget = node_budgets[index]
                if (running["Image"] != report["docker_image"]
                        or running["HostConfig"]["NanoCpus"] != budget["nano_cpus"]
                        or running["HostConfig"]["Memory"] != budget["memory_bytes"]):
                    raise RuntimeError("Kaveon node image or resource cap differs from the recorded aggregate-budget split")
        wait_for(lambda: requests.get(base + "/v1/cluster", headers=headers, timeout=2).json()["active_workers"] == args.workers, processes)
        if args.docker_image:
            # The disposable Engine has no preconfigured catalog. Register the
            # mounted fixture through setup DDL; all workload and schema-gate
            # requests below use the Trino-compatible endpoint.
            bootstrap_kaveon_fixture(
                requests, base, headers,
                include_local_parquet_scan=args.include_local_parquet_scan,
                include_runtime_filter_join=args.include_runtime_filter_join,
            )
        expected_rows = {name: [list(row) for row in db.execute(sql).fetchall()] for name, sql in queries.items()}
        for case_index, (name, sql) in enumerate(queries.items()):
            case = {
                "name": name, "sql": sql, "passed": False,
                "trino_ms": [], "kaveon_ms": [], "kaveon_result_release_ms": [],
                "kaveon_result_pages_fetched": [],
            }
            if args.capture_plans:
                # EXPLAIN uses the exact same query text for both engines and
                # runs before any timed/warmup execution for this case.
                case["plans"] = {
                    "trino": capture_trino_plan(cursor, sql),
                    "kaveon": capture_kaveon_plan(requests, base, headers, sql),
                }
            try:
                expected = [list(row) for row in db.execute(sql).fetchall()]
                # Exact cross-engine correctness is a separate untimed pass so
                # it cannot be hidden by independently matching a tolerant
                # DuckDB reference or affect the reported query timings.
                exact_results = {}
                for engine in correctness_preflight_order(case_index):
                    if engine == "trino":
                        exact_results[engine] = {
                            "rows": [list(row) for row in cursor.execute(sql).fetchall()],
                            "columns": trino_result_schema(cursor),
                        }
                    else:
                        with requests.Session() as exact_session:
                            kaveon_rows, _, _, kaveon_columns, _, _ = execute_kaveon_paged(
                                exact_session, base, headers, sql, capture_telemetry=False, capture_columns=True,
                            )
                            exact_results[engine] = {"rows": kaveon_rows, "columns": normalize_result_schema(kaveon_columns)}
                schema_passed = result_schemas_match(
                    exact_results["kaveon"]["columns"], exact_results["trino"]["columns"],
                )
                values_passed = rows_match_exact(
                    exact_results["kaveon"]["rows"], exact_results["trino"]["rows"],
                )
                case["direct_exact_comparison"] = {
                    "passed": schema_passed and values_passed,
                    "timing_included": False,
                    "execution_order": list(correctness_preflight_order(case_index)),
                    "result_schema_gated": True,
                    "schema_comparison": {
                        "passed": schema_passed,
                        "fields": list(RESULT_SCHEMA_KEYS),
                        "trino_columns": exact_results["trino"]["columns"],
                        "kaveon_columns": exact_results["kaveon"]["columns"],
                    },
                    "values_match_exactly": values_passed,
                }
                if not case["direct_exact_comparison"]["passed"]:
                    raise AssertionError("Kaveon result schema or rows differ exactly from Trino")
                # Alternate execution order through warmups and measured executions.
                for repetition in range(args.repetitions + args.warmups):
                    for engine in (["trino", "kaveon"] if repetition % 2 == 0 else ["kaveon", "trino"]):
                        started = time.perf_counter()
                        if engine == "trino":
                            actual = [list(row) for row in cursor.execute(sql).fetchall()]
                            release_ms = None
                            result_pages_fetched = None
                        else:
                            actual, elapsed, telemetry, release_ms, result_pages_fetched = execute_kaveon_paged(
                                requests, base, headers, sql,
                                capture_telemetry=repetition == args.warmups,
                            )
                        if engine == "trino":
                            elapsed = (time.perf_counter() - started) * 1000
                        if engine == "kaveon" and repetition == args.warmups:
                            case["stages"] = (telemetry or {}).get("stage_count", 0)
                            case["execution_mode"] = (telemetry or {}).get("execution_mode")
                            case["kaveon_telemetry"] = telemetry or {
                                "error": "telemetry capture did not return data",
                                "stages": [], "tasks": [],
                            }
                            # Exact catalog/context counts are intentionally answered
                            # without worker stages. Keep the distributed guard for every
                            # other shape so a real local fallback cannot go unnoticed.
                            metadata_fast_path = (
                                name == "unfiltered_count"
                                and case["execution_mode"] in {"context", "catalog", "coordinator"}
                            )
                            # Warmups establish cache state, not benchmark qualification.
                            # Capture the first measured run's history before enforcing
                            # placement so a local fallback includes its coordinator reason.
                            if args.workers and repetition == args.warmups and not case["stages"] and not metadata_fast_path:
                                raise AssertionError("Distributed query silently fell back to local")
                        if not rows_match(actual, expected):
                            raise AssertionError(f"{engine} rows disagree with DuckDB reading the same Parquet files")
                        if repetition >= args.warmups:
                            case[engine + "_ms"].append(elapsed)
                            if engine == "kaveon":
                                case["kaveon_result_release_ms"].append(release_ms)
                                case["kaveon_result_pages_fetched"].append(result_pages_fetched)
                case["passed"] = True
                case["median_ms"] = {engine: statistics.median(case[engine + "_ms"]) for engine in ["trino", "kaveon"]}
                case["median_result_release_ms"] = (
                    statistics.median(case["kaveon_result_release_ms"])
                    if case["kaveon_result_release_ms"] else None
                )
                case["median_result_pages_fetched"] = (
                    statistics.median(case["kaveon_result_pages_fetched"])
                    if case["kaveon_result_pages_fetched"] else None
                )
                encoded_result = json.dumps(expected, separators=(",", ":")).encode()
                case["result_rows"] = len(expected)
                case["result_sha256"] = hashlib.sha256(encoded_result).hexdigest()
                case["statistics"] = {}
                for engine in ["trino", "kaveon"]:
                    samples = sorted(case[engine + "_ms"])
                    median_seconds = statistics.median(samples) / 1000
                    case["statistics"][engine] = {
                        "min_ms": samples[0], "max_ms": samples[-1],
                        "p95_ms": samples[math.ceil(len(samples) * 0.95) - 1],
                        "p95_method": "nearest rank",
                        "result_rows_per_second_at_median": len(expected) / median_seconds,
                        "result_json_bytes_per_second_at_median": len(encoded_result) / median_seconds,
                    }
            except Exception as error:
                case["error"] = str(error)
            report["cases"].append(case)
            print(f"{'PASS' if case['passed'] else 'FAIL'} {name}", flush=True)
        if args.throughput_rounds:
            throughput = {"concurrency": args.concurrency, "rounds": args.throughput_rounds,
                          "queries_per_round": len(queries) * args.throughput_repeats,
                          "repetitions_per_query_per_round": args.throughput_repeats, "target_ratio": 1.9,
                          "metric": f"successful exact-result queries per second on finite batches of the fixed equal-weight {len(queries)}-query workload",
                          "scope": "Observed aggregate throughput ratio for this fixture, including client submission, complete result retrieval and correctness checks; not engine-wide superiority or a statistical confidence bound.",
                          "connection_policy": "Fresh HTTP session per query for both engines; no cross-thread connection sharing.",
                          "result_lifecycle": "Per-query latency ends at final result delivery; Kaveon's explicit result-state DELETE is measured separately. Finite-batch throughput still includes the DELETE in Kaveon's round wall time, so it represents client lifecycle throughput rather than engine-only throughput.",
                          "warmup": {},
                          "trino": [], "kaveon": [], "passed": True}

            def execute_checked(engine, item):
                name, sql = item
                started = time.perf_counter()
                try:
                    if engine == "trino":
                        conn = trino.dbapi.connect(host="127.0.0.1", port=18080, user="qualification", catalog="lake", schema=run, request_timeout=120)
                        try:
                            actual = [list(row) for row in conn.cursor().execute(sql).fetchall()]
                        finally:
                            conn.close()
                    else:
                        with requests.Session() as session:
                            actual, _, _, _, _ = execute_kaveon_paged(
                                session, base, headers, sql, capture_telemetry=False,
                            )
                    if not rows_match(actual, expected_rows[name]):
                        raise AssertionError("Rows disagree with DuckDB")
                    return {"name": name, "passed": True, "ms": (time.perf_counter() - started) * 1000}
                except Exception as error:
                    return {"name": name, "passed": False, "error": str(error), "ms": (time.perf_counter() - started) * 1000}

            with ThreadPoolExecutor(max_workers=args.concurrency) as executor:
                # Warm the concurrent path and all executor threads before starting measured batches.
                for engine in ["trino", "kaveon"]:
                    futures = [executor.submit(execute_checked, engine, item) for item in list(queries.items()) * args.warmups]
                    results = [future.result() for future in futures]
                    throughput["warmup"][engine] = results
                    throughput["passed"] &= all(item["passed"] for item in results)
                for round_index in range(args.throughput_rounds):
                    for engine in (["trino", "kaveon"] if round_index % 2 == 0 else ["kaveon", "trino"]):
                        started = time.perf_counter()
                        # Identical deterministic rotation distributes long queries across each round.
                        items = list(queries.items())
                        offset = round_index % len(items)
                        items = (items[offset:] + items[:offset]) * args.throughput_repeats
                        futures = [executor.submit(execute_checked, engine, item) for item in items]
                        results = [future.result() for future in futures]
                        seconds = time.perf_counter() - started
                        passed = all(item["passed"] for item in results)
                        throughput["passed"] &= passed
                        throughput[engine].append({"round": round_index + 1, "seconds": seconds, "results": results,
                                                   "successful_qps": sum(item["passed"] for item in results) / seconds})
                        print(f"{'PASS' if passed else 'FAIL'} throughput {engine} round {round_index + 1}", flush=True)
            throughput["aggregate_qps"] = {engine: sum(sum(item["passed"] for item in sample["results"]) for sample in throughput[engine]) / sum(sample["seconds"] for sample in throughput[engine]) for engine in ["trino", "kaveon"]}
            reference_qps = throughput["aggregate_qps"]["trino"]
            throughput["kaveon_over_trino"] = throughput["aggregate_qps"]["kaveon"] / reference_qps if reference_qps else None
            throughput["paired_round_ratios"] = [
                candidate["successful_qps"] / reference["successful_qps"] if reference["successful_qps"] else None
                for candidate, reference in zip(throughput["kaveon"], throughput["trino"], strict=True)
            ]
            throughput["target_met"] = bool(report["publication_workload_gate"] and report["fair_performance_comparison"] and all(case["passed"] for case in report["cases"]) and throughput["passed"] and throughput["kaveon_over_trino"] is not None and throughput["kaveon_over_trino"] >= 1.9)
            report["throughput"] = throughput
    report["passed"] = all(case["passed"] for case in report["cases"]) and report.get("throughput", {}).get("passed", True)
    report["finished_at"] = datetime.now(timezone.utc).isoformat()
    (args.output / "report.json").write_text(json.dumps(report, indent=2), encoding="utf-8")
    return 0 if report["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
