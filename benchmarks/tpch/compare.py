"""Run the pinned 22-query TPC-H SQL corpus against two local Trino endpoints.

This is a result/schema differential runner, not a provisioning tool. Both
endpoints must already expose the same immutable TPC-H table values in the
requested catalogs and schemas. Keep provisioning and dataset identity in the
accompanying manifest; never compare different connector-generated datasets
and call the result a same-data differential.
"""
from __future__ import annotations

import argparse
import ast
from contextlib import closing
import hashlib
import ipaddress
import json
import os
from pathlib import Path
import re
import time
from urllib.parse import urlsplit

import requests
import trino
from trino.auth import JWTAuthentication
from trino.dbapi import connect
from trino.exceptions import HttpError, TrinoDataError, TrinoQueryError

import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

from benchmarks.sql.compare import canonical_json, normalize_columns, normalize_value


ROOT = Path(__file__).resolve().parents[2]
QUERY_FILE = Path(__file__).resolve().parents[2] / "engine" / "qualification" / "fixtures" / "tpch" / "trino-queries.sql"
MAX_HTTP_ERROR_BODY_CHARS = 2048
_SENSITIVE_KEY = re.compile(r"(?:auth|token|secret|password|credential|cookie|api.?key)", re.I)
_BEARER_VALUE = re.compile(r"(?i)\bBearer\s+[A-Za-z0-9._~+/=-]+")
_JWT_VALUE = re.compile(r"\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\b")
_URL_SECRET = re.compile(r"(?i)([?&](?:sig|token|access_token|api_key|key)=)[^&#\s]+")
_INLINE_SECRET = re.compile(
    r"(?i)(\b(?:authorization|access_token|refresh_token|client_secret|password|api_key)\b\s*[:=]\s*)"
    r"(?:Bearer\s+)?(?:\"[^\"]*\"|'[^']*'|[^\s,;}]+)"
)


def local_endpoint(value: str):
    parsed = urlsplit(value)
    if parsed.scheme not in {"http", "https"} or not parsed.hostname:
        raise argparse.ArgumentTypeError("Use a local HTTP(S) coordinator origin.")
    if parsed.path not in {"", "/"} or parsed.username or parsed.password or parsed.query or parsed.fragment:
        raise argparse.ArgumentTypeError("The origin may contain only a local host and optional port.")
    host = parsed.hostname.lower()
    if host != "localhost":
        try:
            if not ipaddress.ip_address(host).is_loopback:
                raise argparse.ArgumentTypeError("Only loopback endpoints are allowed; cloud hosts are rejected.")
        except ValueError as error:
            raise argparse.ArgumentTypeError("Only localhost or a loopback IP address is allowed.") from error
    return parsed


def load_queries(path: Path = QUERY_FILE, *, require_all: bool = True) -> list[dict[str, str]]:
    """Read numbered TPC-H SQL, optionally allowing an ordered Q-number subset."""
    cases: list[dict[str, str]] = []
    current: str | None = None
    chunks: list[str] = []
    for line in path.read_text(encoding="utf-8").splitlines():
        marker = re.fullmatch(r"\s*--\s*Q(\d+)\s*", line, flags=re.IGNORECASE)
        if marker:
            if current is not None:
                cases.append(_finish_query(current, chunks))
            current = f"Q{int(marker.group(1))}"
            chunks = []
        elif current is not None:
            code = line.split("--", 1)[0].strip()
            if code:
                chunks.append(code)
    if current is not None:
        cases.append(_finish_query(current, chunks))
    names = [case["name"] for case in cases]
    valid_names = {f"Q{number}" for number in range(1, 23)}
    if not names or len(names) != len(set(names)) or any(name not in valid_names for name in names):
        raise ValueError("The TPC-H query file must contain unique query IDs from Q1 through Q22.")
    if [int(name[1:]) for name in names] != sorted(int(name[1:]) for name in names):
        raise ValueError("The TPC-H query file must keep selected queries in canonical order.")
    if require_all and names != [f"Q{number}" for number in range(1, 23)]:
        raise ValueError("The canonical TPC-H query file must contain each numbered Q1–Q22 exactly once and in order.")
    return cases


def _finish_query(name: str, chunks: list[str]) -> dict[str, str]:
    sql = "\n".join(chunks).strip()
    if not sql.upper().startswith(("SELECT", "WITH")) or not sql.endswith(";"):
        raise ValueError(f"{name} is not one read-only SELECT statement")
    if ";" in sql[:-1]:
        raise ValueError(f"{name} contains more than one SQL statement")
    return {"name": name, "sql": sql[:-1].rstrip()}


def _has_top_level_order_by(sql: str) -> bool:
    depth = 0
    quote: str | None = None
    i = 0
    while i < len(sql):
        char = sql[i]
        if quote:
            if char == quote:
                if i + 1 < len(sql) and sql[i + 1] == quote:
                    i += 2
                    continue
                quote = None
        elif char in "'\"`":
            quote = char
        elif char == "(":
            depth += 1
        elif char == ")":
            depth = max(0, depth - 1)
        elif depth == 0 and sql[i:i + 8].upper() == "ORDER BY":
            left_ok = i == 0 or not (sql[i - 1].isalnum() or sql[i - 1] == "_")
            right_ok = i + 8 == len(sql) or not (sql[i + 8].isalnum() or sql[i + 8] == "_")
            if left_ok and right_ok:
                return True
        i += 1
    return False


def _origin_address(origin):
    return origin.scheme, origin.hostname, origin.port or (443 if origin.scheme == "https" else 80)


def extract_query_id(cursor) -> str | None:
    """Read the Trino protocol query ID, including after a fetch error."""
    query = getattr(cursor, "_query", None)
    query_id = getattr(query, "query_id", None)
    if not query_id:
        query_id = getattr(query, "_query_id", None)
    return str(query_id) if query_id else None


def summarize_kaveon_query_record(record: dict, query_id: str) -> dict:
    """Keep planning diagnostics small and stable for the local report."""
    timings = record.get("timings")
    timings = timings if isinstance(timings, dict) else {}
    timing_summary = {
        key: timings.get(key)
        for key in ("analysis_us", "planning_us", "execution_us", "result_serialization_us")
    }
    phases = timings.get("planning_phases")
    summary = {
        "query_id": query_id,
        "state": record.get("state"),
        "elapsed_ms": record.get("elapsed_ms"),
        "admission_wait_ms": record.get("admission_wait_ms"),
        "row_count": record.get("row_count"),
        "timings": timing_summary,
        "planning_us": timings.get("planning_us"),
        "planning_phases": phases if isinstance(phases, dict) else None,
    }
    placement = record.get("execution")
    if isinstance(placement, dict):
        summary["execution"] = {
            key: placement.get(key)
            for key in ("mode", "detail")
            if placement.get(key) is not None
        }
    # Distributed parity runs need enough task-level evidence to distinguish
    # slow execution from exchange, queue, or admission delay. Keep this
    # compact; the source query record remains the authoritative full detail.
    stage_rows = []
    for stage in record.get("stages", []):
        if not isinstance(stage, dict):
            continue
        tasks = []
        for task in stage.get("tasks", []):
            if not isinstance(task, dict):
                continue
            execution = task.get("execution")
            execution = execution if isinstance(execution, dict) else {}
            tasks.append({
                "node_id": task.get("node_id"),
                "elapsed_us": task.get("elapsed_us"),
                "output_rows": task.get("output_rows"),
                "execution": {
                    key: execution.get(key)
                    for key in (
                        "compute_wall_us", "compute_queue_us", "admission_wait_us",
                        "exchange_input_payloads", "exchange_input_bytes",
                        "exchange_fetch_us", "exchange_decode_us", "exchange_hash_us",
                        "exchange_encode_us", "exchange_upload_us",
                        "aggregate_input_rows", "aggregate_groups_created",
                        # Bounded opt-in capture used by the local Q5/Q9
                        # distributed floating-SUM investigation. Keep these
                        # fields in the qualification receipt so worker
                        # partial states are not silently discarded.
                        "diagnostic_capture_stage", "diagnostic_task_stage",
                        "diagnostic_partial_columns", "diagnostic_partial_rows",
                    )
                    if key in execution
                },
            })
        stage_rows.append({
            "stage_id": stage.get("stage_id"),
            "operator": stage.get("operator"),
            "state": stage.get("state"),
            "task_count": stage.get("task_count"),
            "completed_tasks": stage.get("completed_tasks"),
            "elapsed_us": stage.get("elapsed_us"),
            "tasks": tasks,
        })
    if stage_rows:
        summary["stages"] = stage_rows
    # The statement HTTP response intentionally keeps task failures generic.
    # Retain the bounded query-history diagnosis in local qualification output
    # so a failed corpus case can be traced to its actual Engine error.
    error = record.get("error")
    if isinstance(error, str) and error:
        summary["error"] = _redact_http_error_text(error, limit=512)
    error_code = record.get("error_code")
    if isinstance(error_code, str) and error_code:
        summary["error_code"] = error_code[:128]
    return summary


def find_kaveon_query_id(origin, sql: str, source: str) -> str | None:
    """Recover a submitted query ID when the client failed before retaining it."""
    endpoint = origin.geturl().rstrip("/") + "/v1/query"
    try:
        response = requests.get(endpoint, timeout=3)
        response.raise_for_status()
        records = response.json()
    except (requests.RequestException, ValueError):
        return None
    if not isinstance(records, list):
        return None
    matches = [
        record for record in records
        if isinstance(record, dict)
        and record.get("sql") == sql
        and isinstance(record.get("context"), dict)
        and record["context"].get("source") == source
        and isinstance(record.get("id"), str)
    ]
    if not matches:
        return None
    latest = max(matches, key=lambda record: record.get("submitted_at_ms", 0))
    return latest["id"]


def fetch_kaveon_query_diagnostics(origin, query_id: str) -> dict:
    """Fetch the Engine query record; preserve the ID if it is unavailable."""
    endpoint = origin.geturl().rstrip("/") + "/v1/query/" + query_id
    try:
        response = requests.get(endpoint, timeout=3)
        response.raise_for_status()
        record = response.json()
        if not isinstance(record, dict):
            raise ValueError("query record response is not an object")
        return summarize_kaveon_query_record(record, query_id)
    except (requests.RequestException, ValueError) as error:
        return {
            "query_id": query_id,
            "state": None,
            "planning_us": None,
            "planning_phases": None,
            "record_error": f"{type(error).__name__}: {error}",
        }


def _redact_http_error_text(value: str, *, limit: int = MAX_HTTP_ERROR_BODY_CHARS) -> str:
    """Bound and redact secrets from a response body before storing it locally."""
    value = _BEARER_VALUE.sub("Bearer [REDACTED]", value)
    value = _JWT_VALUE.sub("[REDACTED_JWT]", value)
    value = _URL_SECRET.sub(r"\1[REDACTED]", value)
    value = _INLINE_SECRET.sub(r"\1[REDACTED]", value)
    return value[:limit]


def _safe_http_error_value(value, *, depth: int = 0):
    """Keep small diagnostic JSON only; drop credential-bearing fields."""
    if depth > 5:
        return "[TRUNCATED]"
    if isinstance(value, dict):
        safe = {}
        for key, item in list(value.items())[:64]:
            key_text = str(key)
            if _SENSITIVE_KEY.search(key_text):
                continue
            safe[key_text[:80]] = _safe_http_error_value(item, depth=depth + 1)
        return safe
    if isinstance(value, list):
        return [_safe_http_error_value(item, depth=depth + 1) for item in value[:64]]
    if isinstance(value, str):
        return _redact_http_error_text(value, limit=512)
    if value is None or isinstance(value, (bool, int, float)):
        return value
    return _redact_http_error_text(str(value), limit=512)


def _error_field(value, accepted_names: set[str], *, depth: int = 0):
    if depth > 5:
        return None
    if isinstance(value, dict):
        for key, item in value.items():
            if str(key).casefold() in accepted_names and isinstance(item, str) and item:
                return _redact_http_error_text(item, limit=256)
        for item in value.values():
            found = _error_field(item, accepted_names, depth=depth + 1)
            if found is not None:
                return found
    elif isinstance(value, list):
        for item in value[:64]:
            found = _error_field(item, accepted_names, depth=depth + 1)
            if found is not None:
                return found
    return None


def client_http_error_details(error: Exception) -> dict:
    """Capture bounded, sanitized status/body identity from Trino client's HttpError.

    ``trino`` currently puts the HTTP body in ``str(error)`` as a Python bytes
    literal. Parse that literal (never eval it), then retain only safe JSON/text
    diagnostics. Authorization headers are not included in this report.
    """
    message = str(error)
    status_match = re.search(r"\berror\s+(\d{3})\b", message)
    result = {
        "name": type(error).__name__,
        "status": int(status_match.group(1)) if status_match else None,
        "response_body": None,
        "error_name": None,
        "query_id": None,
    }
    body_match = re.search(r"\berror\s+\d{3}:\s*(.*)$", message, re.S)
    if not body_match:
        return result

    body_repr = body_match.group(1).strip()
    try:
        parsed_repr = ast.literal_eval(body_repr)
        if isinstance(parsed_repr, bytes):
            body_text = parsed_repr.decode("utf-8", errors="replace")
        elif isinstance(parsed_repr, str):
            body_text = parsed_repr
        else:
            body_text = str(parsed_repr)
    except (SyntaxError, ValueError):
        body_text = body_repr

    try:
        body_value = json.loads(body_text)
    except (json.JSONDecodeError, TypeError):
        result["response_body"] = _redact_http_error_text(body_text)
        return result

    safe_value = _safe_http_error_value(body_value)
    encoded = json.dumps(safe_value, ensure_ascii=False, separators=(",", ":"))
    result["response_body"] = _redact_http_error_text(encoded)
    result["error_name"] = _error_field(
        body_value,
        {"errorname", "error_name", "exception", "exception_name"},
    )
    query_id = _error_field(body_value, {"queryid", "query_id"})
    if query_id is None:
        query_id = _error_field(body_value, {"id"})
    if query_id and re.fullmatch(r"[A-Za-z0-9_-]{1,128}", query_id):
        result["query_id"] = query_id
    return result


def _verify_trino(origin, expected_version: str) -> str:
    response = requests.get(origin.geturl().rstrip("/") + "/v1/info", timeout=10)
    response.raise_for_status()
    version = str(response.json()["nodeVersion"]["version"])
    if version != expected_version:
        raise ValueError(f"Expected local Trino {expected_version}, found {version}.")
    return version


def run_query(origin, sql: str, *, catalog: str, schema: str, token: str | None,
              ordered: bool, capture_query_diagnostics: bool = False,
              defer_query_diagnostics: bool = False,
              request_timeout: int = 300,
              session_properties: dict[str, str] | None = None) -> dict:
    scheme, host, port = _origin_address(origin)
    options = {
        "host": host, "port": port, "http_scheme": scheme,
        "user": "local-tpch-parity", "source": "kaveon-tpch-trino-parity",
        "catalog": catalog, "schema": schema, "request_timeout": request_timeout,
    }
    if token:
        options["auth"] = JWTAuthentication(token)
    if session_properties:
        options["session_properties"] = session_properties
    with closing(connect(**options)) as connection:
        with closing(connection.cursor()) as cursor:
            outcome = None
            try:
                cursor.execute(sql)
                rows = [[normalize_value(value) for value in row] for row in cursor.fetchall()]
                if not ordered:
                    rows.sort(key=canonical_json)
                outcome = {"columns": normalize_columns(cursor._query.columns), "rows": rows}
            except TrinoQueryError as error:
                outcome = {"error": {
                    "name": error.error_name,
                    "type": error.error_type,
                    "code": error.error_code,
                }}
            except HttpError as error:
                outcome = {"client_http_error": client_http_error_details(error)}
            except (TrinoDataError, KeyError, TypeError, ValueError) as error:
                outcome = {"client_protocol_error": {
                    "name": type(error).__name__, "message": str(error),
                }}
            except Exception as error:
                if not capture_query_diagnostics:
                    raise
                outcome = {"client_error": {
                    "name": type(error).__name__, "message": str(error),
                }}
            finally:
                if capture_query_diagnostics:
                    query_id = extract_query_id(cursor)
                    if query_id is None and outcome is not None:
                        http_error = outcome.get("client_http_error")
                        if isinstance(http_error, dict):
                            query_id = http_error.get("query_id")
                    if outcome is not None:
                        if defer_query_diagnostics:
                            outcome["_query_id"] = query_id
                        else:
                            if query_id is None:
                                query_id = find_kaveon_query_id(origin, sql, options["source"])
                            if query_id is None:
                                diagnostics = {
                                    "query_id": None,
                                    "state": None,
                                    "planning_us": None,
                                    "planning_phases": None,
                                    "record_error": "Trino client did not expose a query ID",
                                }
                            else:
                                diagnostics = fetch_kaveon_query_diagnostics(origin, query_id)
                            outcome["query_diagnostics"] = diagnostics
    return outcome or {"client_error": {"name": "UnknownError", "message": "No query result"}}


def summarize_repeated_outcomes(outcomes: list[dict]) -> dict:
    """Report whether repeated executions are stable, retaining distinct values.

    Floating-point aggregates can vary with execution/reduction order. A single
    reference run is therefore insufficient to label a bitwise mismatch as an
    Engine incompatibility. The caller opts into repetitions for correctness
    qualification; these results must not be used as latency samples.
    """
    distinct: dict[str, dict] = {}
    for outcome in outcomes:
        key = canonical_json(outcome)
        if key in distinct:
            distinct[key]["count"] += 1
        else:
            distinct[key] = {"count": 1, "result": outcome}
    variants = list(distinct.values())
    return {
        "runs": len(outcomes),
        "stable": len(variants) <= 1,
        "distinct_result_count": len(variants),
        "distinct_results": variants if len(variants) > 1 else [],
    }


def execute(args) -> dict:
    if _origin_address(args.kaveon) == _origin_address(args.trino):
        raise ValueError("Two distinct loopback coordinators are required.")
    version = _verify_trino(args.trino, args.expected_reference_version)
    token = os.environ.get(args.kaveon_token_env)
    request_timeout = getattr(args, "query_timeout_seconds", 300)
    trino_task_concurrency = int(getattr(args, "trino_task_concurrency", 1))
    reference_repeat_count = int(getattr(args, "reference_repeat_count", 1))
    kaveon_repeat_count = int(getattr(args, "kaveon_repeat_count", 1))
    if trino_task_concurrency < 1:
        raise ValueError("Trino task_concurrency must be a positive integer.")
    if reference_repeat_count < 1 or kaveon_repeat_count < 1:
        raise ValueError("Engine repeat counts must be positive integers.")
    reference_session_properties = {"task_concurrency": str(trino_task_concurrency)}
    cases = load_queries(args.queries, require_all=args.queries.resolve() == QUERY_FILE.resolve())
    explain_queries = set(getattr(args, "explain", None) or ())
    unknown_explanations = explain_queries - {case["name"] for case in cases}
    if unknown_explanations:
        raise ValueError(f"Cannot explain queries outside the selected corpus: {sorted(unknown_explanations)}")
    manifest_sha = hashlib.sha256(args.dataset_manifest.read_bytes()).hexdigest()
    manifest = json.loads(args.dataset_manifest.read_text(encoding="utf-8"))
    if not isinstance(manifest, dict) or not manifest.get("dataset_id") or not manifest.get("tables"):
        raise ValueError("Dataset manifest must identify dataset_id and nonempty tables.")
    outcomes = []
    diagnostic_cases = []
    for case_index, case in enumerate(cases):
        ordered = _has_top_level_order_by(case["sql"])
        def timed_query(engine: str) -> tuple[dict, float]:
            started = time.perf_counter_ns()
            if engine == "trino":
                result = run_query(
                    args.trino, case["sql"], catalog=args.trino_catalog,
                    schema=args.trino_schema, token=None, ordered=ordered,
                    request_timeout=request_timeout,
                    session_properties=reference_session_properties,
                )
            else:
                result = run_query(
                    args.kaveon, case["sql"], catalog=args.kaveon_catalog,
                    schema=args.kaveon_schema, token=token, ordered=ordered,
                    capture_query_diagnostics=True,
                    defer_query_diagnostics=True,
                    request_timeout=request_timeout,
                )
            return result, (time.perf_counter_ns() - started) / 1_000_000

        # Repetition is an exactness/stability probe. Only the first run from
        # each Engine contributes to the ordinary client-wall field; do not
        # interpret those timings as a performance comparison when repeating.
        kaveon_first = bool(getattr(args, "kaveon_first", False)) or case_index % 2 == 1
        def repeated_queries(engine: str, count: int) -> tuple[list[dict], list[float]]:
            results, timings = [], []
            for _ in range(count):
                result, elapsed_ms = timed_query(engine)
                results.append(result)
                timings.append(elapsed_ms)
            return results, timings

        if kaveon_first:
            actual_results, kaveon_wall_samples = repeated_queries(
                "kaveon", kaveon_repeat_count
            )
            expected_results, trino_wall_samples = repeated_queries(
                "trino", reference_repeat_count
            )
        else:
            expected_results, trino_wall_samples = repeated_queries(
                "trino", reference_repeat_count
            )
            actual_results, kaveon_wall_samples = repeated_queries(
                "kaveon", kaveon_repeat_count
            )
        query_id = None
        for result in actual_results:
            observed_query_id = result.pop("_query_id", None)
            if query_id is None:
                query_id = observed_query_id
        expected, actual = expected_results[0], actual_results[0]
        trino_wall_ms, kaveon_wall_ms = trino_wall_samples[0], kaveon_wall_samples[0]
        reference_stability = summarize_repeated_outcomes(expected_results)
        kaveon_stability = summarize_repeated_outcomes(actual_results)
        if query_id is None:
            query_id = find_kaveon_query_id(args.kaveon, case["sql"], "kaveon-tpch-trino-parity")
        kaveon_query = (
            fetch_kaveon_query_diagnostics(args.kaveon, query_id)
            if query_id is not None
            else {
                "query_id": None,
                "state": None,
                "planning_us": None,
                "planning_phases": None,
                "record_error": "Trino client did not expose a query ID",
            }
        )
        exact_sample_match = expected == actual
        exact = (
            exact_sample_match
            and reference_stability["stable"]
            and kaveon_stability["stable"]
        )
        if not reference_stability["stable"]:
            case_outcome = "reference_nondeterministic"
        elif not kaveon_stability["stable"]:
            case_outcome = "kaveon_nondeterministic"
        else:
            case_outcome = "exact" if exact_sample_match else "mismatch"
        outcome = {"name": case["name"], "sql": case["sql"],
                   "order_sensitive": ordered,
                   "outcome": case_outcome,
                   "reference": expected, "kaveon": actual,
                   "exact_first_sample_match": exact_sample_match,
                   "reference_stability": reference_stability,
                   "kaveon_stability": kaveon_stability,
                   "kaveon_matches_any_reference_result": any(
                       candidate == actual for candidate in expected_results
                   ),
                   "kaveon_query": kaveon_query,
                   "client_wall_ms": {"trino": trino_wall_ms, "kaveon": kaveon_wall_ms},
                   "repeat_timings_ms": {
                       "trino": trino_wall_samples,
                       "kaveon": kaveon_wall_samples,
                   } if reference_repeat_count > 1 or kaveon_repeat_count > 1 else None,
                   "timing_order": "kaveon_then_trino" if kaveon_first else "trino_then_kaveon"}
        outcomes.append(outcome)
        if not exact or case["name"] in explain_queries:
            diagnostic_cases.append((case, outcome))
        status = "PASS" if exact else (
            "UNSTABLE REF" if not reference_stability["stable"] else
            "UNSTABLE KAVEON" if not kaveon_stability["stable"] else "FAIL"
        )
        print(f"{status} {case['name']}")
    # Plan capture runs after the timed corpus so diagnostic work cannot warm
    # storage or result caches for a later query's measurement.
    for case, outcome in diagnostic_cases:
        explain_sql = f"EXPLAIN (TYPE DISTRIBUTED) {case['sql']}"
        outcome["plan_diagnostics"] = {
            "trino": run_query(
                args.trino, explain_sql, catalog=args.trino_catalog,
                schema=args.trino_schema, token=None, ordered=True,
                request_timeout=request_timeout,
                session_properties=reference_session_properties,
            ),
            "kaveon": run_query(
                args.kaveon, explain_sql, catalog=args.kaveon_catalog,
                schema=args.kaveon_schema, token=token, ordered=True,
                request_timeout=request_timeout,
            ),
        }
    passed = sum(case["outcome"] == "exact" for case in outcomes)
    return {
        "schema_version": 1,
        "qualification": "local Trino TPC-H exact SQL result/schema differential; optional repeated runs identify Engine result instability and nondeterministic reference outputs; repetition runs are correctness probes, not performance samples",
        "timing_scope": "Client wall time from connection creation through full result fetch; excludes service startup and includes client, transport, execution, and serialization time. Engine order alternates over the canonical corpus; one pass per query with uncontrolled cache and filesystem temperature is not cold/warm qualification.",
        "reference": {"engine": "Trino", "version": version},
        "reference_session_properties": reference_session_properties,
        "reference_repeat_count": reference_repeat_count,
        "kaveon_repeat_count": kaveon_repeat_count,
        "client_version": trino.__version__,
        "endpoints": {"kaveon": args.kaveon.geturl(), "trino": args.trino.geturl()},
        "catalogs": {"kaveon": [args.kaveon_catalog, args.kaveon_schema],
                      "trino": [args.trino_catalog, args.trino_schema]},
        "dataset_manifest_sha256": manifest_sha,
        "dataset_id": manifest["dataset_id"],
        "dataset_tables": manifest["tables"],
        "query_file_sha256": hashlib.sha256(args.queries.read_bytes()).hexdigest(),
        "passed": passed, "total": len(outcomes), "cases": outcomes,
    }


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--kaveon", type=local_endpoint, required=True)
    parser.add_argument("--trino", type=local_endpoint, required=True)
    parser.add_argument("--expected-reference-version", default="483")
    parser.add_argument("--kaveon-catalog", default="Kaveon")
    parser.add_argument("--kaveon-schema", default="tpch")
    parser.add_argument("--trino-catalog", default="lake")
    parser.add_argument("--trino-schema", default="tpch")
    parser.add_argument("--trino-task-concurrency", type=int, default=1,
                        help="Set Trino task_concurrency for exact-result comparison (default: 1; does not guarantee deterministic floating aggregates).")
    parser.add_argument("--reference-repeat-count", type=int, default=1,
                        help="Repeat each Trino query for reference stability checks; >1 is correctness-only, not performance qualification.")
    parser.add_argument("--kaveon-repeat-count", type=int, default=1,
                        help="Repeat each Kaveon query for result stability checks; >1 is correctness-only, not performance qualification.")
    parser.add_argument("--kaveon-first", action="store_true",
                        help="Measure Kaveon before Trino; use the opposite order for paired repeats.")
    parser.add_argument("--queries", type=Path, default=QUERY_FILE)
    parser.add_argument("--explain", action="append", default=[], metavar="Qn",
                        help="Capture both distributed plans for a selected query (repeatable).")
    parser.add_argument("--dataset-manifest", type=Path, required=True,
                        help="Manifest identifying identical immutable data visible to both endpoints.")
    parser.add_argument("--kaveon-token-env", default="KAVEON_TRINO_CLIENT_TOKEN")
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args(argv)
    try:
        report = execute(args)
    except (requests.RequestException, KeyError, ValueError, OSError, json.JSONDecodeError) as error:
        parser.error(str(error))
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(json.dumps(report, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    print(f"{report['passed']}/{report['total']} exact against Trino {report['reference']['version']}")
    return 0 if report["passed"] == report["total"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
