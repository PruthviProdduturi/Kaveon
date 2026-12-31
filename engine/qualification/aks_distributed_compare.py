"""Run an exclusive, resource-matched multi-worker Kaveon/Trino AKS comparison."""

import argparse
import base64
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timezone
from email.utils import format_datetime
import hashlib
import json
import math
import os
from pathlib import Path
import re
import ssl
import statistics
import subprocess
import sys
import time
from urllib.error import HTTPError
from urllib.parse import quote, urlencode, urljoin
from urllib.request import Request, urlopen

if __package__:
    from .manifest_integrity import validate_manifest_payload
    from .aks_504m_policy import SCALE_504M_POLICY, SCALE_504M_QUERY_IDS
    from .trino_result_contract import expected_error_matches, results_match
else:
    from manifest_integrity import validate_manifest_payload
    from aks_504m_policy import SCALE_504M_POLICY, SCALE_504M_QUERY_IDS
    from trino_result_contract import expected_error_matches, results_match


def utcnow():
    return datetime.now(timezone.utc).isoformat()


def write_progress_checkpoint(output, *, started_at, engine, round_index,
                              completed_rounds, cases_completed, throughput_rounds,
                              phase=None):
    """Atomically publish bounded progress for a long qualification run."""
    output = Path(output)
    progress = output.with_name(output.name + ".progress.json")
    payload = {
        "schema_version": 1,
        "started_at": started_at,
        "updated_at": utcnow(),
        "state": "running",
        "current_engine": engine,
        "current_round": round_index,
        "completed_rounds": completed_rounds,
        "cases_completed": cases_completed,
        "throughput_rounds": throughput_rounds,
        "phase": phase,
        "final_report": str(output),
    }
    temporary = progress.with_name(progress.name + ".tmp")
    temporary.write_text(json.dumps(payload, indent=2) + "\n")
    temporary.replace(progress)
    return progress


def write_report_checkpoint(output, report, *, phase, completed_rounds):
    """Persist completed benchmark phases so an interrupted Job keeps its data."""
    output = Path(output)
    snapshot = dict(report)
    snapshot["checkpoint"] = {
        "state": "running",
        "phase": phase,
        "completed_rounds": completed_rounds,
        "updated_at": utcnow(),
    }
    temporary = output.with_name(output.name + ".checkpoint.tmp")
    temporary.write_text(json.dumps(snapshot, indent=2) + "\n")
    temporary.replace(output)
    return output


def write_sample_checkpoint(output, report, *, started_at, engine, round_index,
                            completed_rounds, cases_completed, throughput_rounds,
                            phase):
    """Persist exact-result latency evidence after each completed sample."""
    write_progress_checkpoint(
        output,
        started_at=started_at,
        engine=engine,
        round_index=round_index,
        completed_rounds=completed_rounds,
        cases_completed=cases_completed,
        throughput_rounds=throughput_rounds,
        phase=phase,
    )
    return write_report_checkpoint(
        output, report, phase=phase, completed_rounds=completed_rounds
    )


def canonical_hash(rows):
    return hashlib.sha256(json.dumps(rows, separators=(",", ":")).encode()).hexdigest()


EXECUTION_SUM_FIELDS = (
    "admission_wait_us", "exchange_input_payloads", "exchange_input_bytes",
    "exchange_fetch_us", "exchange_decode_batches", "exchange_decode_bytes",
    "exchange_decode_us", "exchange_output_copies", "exchange_output_bytes",
    "exchange_encode_us", "exchange_upload_us", "exchange_hash_us",
    "exchange_copy_us", "exchange_copy_allocations", "exchange_copied_bytes",
    "compute_queue_us", "compute_wall_us", "spill_bytes_written",
    "spill_runs_written", "spill_compactions", "spill_compaction_input_bytes",
    "memory_reservation_calls", "memory_reservation_bytes", "aggregate_input_rows",
    "aggregate_groups_created", "aggregate_distinct_values_admitted",
)
EXECUTION_MAX_FIELDS = ("memory_peak_bytes", "spill_peak_bytes")
TRINO_STATEMENT_METRIC_FIELDS = (
    "cpuTimeMillis", "wallTimeMillis", "queuedTimeMillis", "elapsedTimeMillis",
    "planningTimeMillis", "analysisTimeMillis", "finishingTimeMillis",
    "physicalInputTimeMillis", "processedRows", "processedBytes",
    "physicalInputBytes", "physicalWrittenBytes", "internalNetworkInputBytes",
    "peakMemoryBytes", "spilledBytes", "totalSplits", "completedSplits", "nodes",
)
SCAN_SUM_FIELDS = (
    "files_considered", "files_opened", "files_pruned_by_partition", "files_skipped",
    "decoded_batch_cache_hits", "decoded_batch_cache_misses",
    "decoded_batch_cache_evictions", "decoded_batch_cache_singleflight_waits",
    "row_groups_considered", "row_groups_selected", "row_groups_pruned_by_bloom",
    "bloom_filters_read", "bloom_filter_bytes_read", "rows_selected", "rows_emitted",
    "compressed_bytes_selected", "compressed_bytes_read", "remote_bytes_read",
    "local_bytes_read", "row_filter_rows_examined", "row_filter_rows_admitted",
    "runtime_filters_applied", "runtime_filter_values", "batches_emitted",
    "snapshot_ns", "footer_ns", "read_ns", "object_metadata_cache_hits",
    "object_store_cache_hits",
)
SCAN_MAX_FIELDS = ("max_concurrent_reader_calls",)


def merge_stage_execution(target, stages):
    """Retain bounded, additive task evidence keyed by stable stage ID."""
    for stage in stages or []:
        stage_id = str(stage.get("stage_id"))
        summary = target.setdefault(stage_id, {
            "samples": 0, "tasks_observed": 0, "tasks_with_metrics": 0,
            "tasks_with_cpu": 0, "compute_cpu_us": 0,
            **{field: 0 for field in EXECUTION_SUM_FIELDS + EXECUTION_MAX_FIELDS},
            **{field: None for field in SCAN_SUM_FIELDS + SCAN_MAX_FIELDS},
            "scan_fields_missing": {
                field: 0 for field in SCAN_SUM_FIELDS + SCAN_MAX_FIELDS
            },
        })
        summary["samples"] += 1
        for task in stage.get("tasks") or []:
            summary["tasks_observed"] += 1
            scan = task.get("scan")
            for field in SCAN_SUM_FIELDS:
                value = scan.get(field) if isinstance(scan, dict) else None
                if isinstance(value, int) and not isinstance(value, bool) and value >= 0:
                    summary[field] = (summary[field] or 0) + value
                else:
                    summary["scan_fields_missing"][field] += 1
            for field in SCAN_MAX_FIELDS:
                value = scan.get(field) if isinstance(scan, dict) else None
                if isinstance(value, int) and not isinstance(value, bool) and value >= 0:
                    summary[field] = max(summary[field] or 0, value)
                else:
                    summary["scan_fields_missing"][field] += 1
            metrics = task.get("execution")
            if not isinstance(metrics, dict):
                continue
            summary["tasks_with_metrics"] += 1
            cpu = metrics.get("compute_cpu_us")
            if isinstance(cpu, int) and not isinstance(cpu, bool) and cpu >= 0:
                summary["tasks_with_cpu"] += 1
                summary["compute_cpu_us"] += cpu
            for field in EXECUTION_SUM_FIELDS:
                value = metrics.get(field)
                if isinstance(value, int) and not isinstance(value, bool) and value >= 0:
                    summary[field] += value
            for field in EXECUTION_MAX_FIELDS:
                value = metrics.get(field)
                if isinstance(value, int) and not isinstance(value, bool) and value >= 0:
                    summary[field] = max(summary[field], value)
    return target


def summarize_stage_execution(stages):
    """Return bounded task counters for one query instead of only a round total."""
    return merge_stage_execution({}, stages)


def query_admission_wait_ms(query_record):
    """Read the query-level timer rather than summing task-level copies."""
    value = query_record.get("admission_wait_ms") if isinstance(query_record, dict) else None
    return value if isinstance(value, int) and not isinstance(value, bool) and value >= 0 else None


def http(method, url, headers=None, body=None, context=None, timeout=180):
    payload = None if body is None else (body if isinstance(body, bytes) else json.dumps(body).encode())
    request = Request(url, data=payload, headers=headers or {}, method=method)
    try:
        with urlopen(request, context=context, timeout=timeout) as response:
            raw = response.read()
            return response.status, dict(response.headers.items()), json.loads(raw) if raw else None
    except HTTPError as error:
        raw = error.read()
        detail = raw.decode(errors="replace")[:4000]
        code = error.headers.get("x-ms-error-code") if error.headers else None
        request_id = error.headers.get("x-ms-request-id") if error.headers else None
        diagnostics = ", ".join(
            f"{name}={value}" for name, value in (
                ("x-ms-error-code", code), ("x-ms-request-id", request_id)
            ) if value
        )
        suffix = f" ({diagnostics})" if diagnostics else ""
        raise RuntimeError(f"{method} {url} returned HTTP {error.code}{suffix}: {detail}") from error


class Kubernetes:
    def __init__(self, namespace):
        self.namespace = namespace
        self.base = "https://kubernetes.default.svc"
        self.token_path = Path("/var/run/secrets/kubernetes.io/serviceaccount/token")
        self.context = ssl.create_default_context(cafile="/var/run/secrets/kubernetes.io/serviceaccount/ca.crt")

    @property
    def token(self):
        # A projected service-account token is rotated on disk about hourly; a
        # six-round run outlives the first one, so read it for every request.
        return self.token_path.read_text().strip()

    def request(self, method, path, body=None):
        headers = {"Authorization": "Bearer " + self.token, "Accept": "application/json"}
        if body is not None:
            headers["Content-Type"] = "application/merge-patch+json"
        return http(method, self.base + path, headers, body, self.context)[2]

    def statefulset(self, name):
        return self.request("GET", f"/apis/apps/v1/namespaces/{self.namespace}/statefulsets/{name}")

    def scale(self, name, replicas):
        self.request("PATCH", f"/apis/apps/v1/namespaces/{self.namespace}/statefulsets/{name}/scale",
                     {"spec": {"replicas": replicas}})

    def wait_ready(self, name, replicas, timeout=600):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            item = self.statefulset(name)
            status = item.get("status") or {}
            if replicas == 0:
                if status.get("replicas", 0) == 0:
                    return item
            elif status.get("readyReplicas", 0) == replicas and status.get("currentReplicas", 0) == replicas:
                return item
            time.sleep(3)
        raise TimeoutError(f"StatefulSet {name} did not reach {replicas} ready replicas")

    def wait_pods_gone(self, statefulset_name, timeout=300):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            found = [pod for pod in self.pods() if pod["metadata"].get("namespace") == self.namespace
                     and any(owner.get("kind") == "StatefulSet" and owner.get("name") == statefulset_name
                             for owner in pod["metadata"].get("ownerReferences", []))]
            if not found:
                return
            time.sleep(3)
        raise TimeoutError(f"StatefulSet {statefulset_name} pods did not terminate")

    def pods(self):
        return self.request("GET", "/api/v1/pods").get("items", [])

    def nodes(self):
        return self.request("GET", "/api/v1/nodes").get("items", [])


def pod_resources(sts):
    container = sts["spec"]["template"]["spec"]["containers"][0]
    return container.get("resources") or {}


def image(sts):
    return sts["spec"]["template"]["spec"]["containers"][0]["image"]


def desired(sts):
    return sts.get("spec", {}).get("replicas", 0)


def validate_trino_client_contract_report(report, *, expected_image_digest,
                                          expected_reference_version="483",
                                          expected_client_version="0.339.0"):
    """Fail closed unless the report covers this image and the complete frozen corpus."""
    fixture_path = Path(__file__).parent / "fixtures" / "trino-client-contract.json"
    fixture_bytes = fixture_path.read_bytes()
    fixture = json.loads(fixture_bytes)
    expected_by_name = {case["name"]: case for case in fixture}
    expected_cases = set(expected_by_name)
    if len(expected_by_name) != len(fixture):
        raise RuntimeError("Trino DB-API client contract fixture contains duplicate case names.")
    expected_fixture_sha256 = hashlib.sha256(fixture_bytes).hexdigest()
    if report.get("fixture_sha256") != expected_fixture_sha256:
        raise RuntimeError("Trino DB-API client contract used a different fixture digest.")
    if report.get("reference_version") != expected_reference_version:
        raise RuntimeError(
            f"Trino DB-API client contract used reference version "
            f"{report.get('reference_version')!r}, expected {expected_reference_version!r}."
        )
    if report.get("client_version") != expected_client_version:
        raise RuntimeError(
            f"Trino DB-API client contract used client version "
            f"{report.get('client_version')!r}, expected {expected_client_version!r}."
        )
    if report.get("kaveon_image_id") != expected_image_digest:
        raise RuntimeError("Trino DB-API client contract did not test the expected Kaveon image digest.")
    if (report.get("deployment_environment") != "AKS"
            or report.get("execution_attestation") != {
                "runner": "aks_distributed_compare",
                "endpoint_scope": "in-cluster-service-dns",
            }):
        raise RuntimeError("Trino DB-API client contract lacks the AKS in-cluster execution attestation.")
    cases = report.get("cases")
    if not isinstance(cases, dict) or set(cases) != expected_cases:
        actual_cases = set(cases) if isinstance(cases, dict) else set()
        raise RuntimeError(
            f"Trino DB-API client contract corpus mismatch: "
            f"{len(actual_cases)}/{len(expected_cases)} expected cases."
        )
    def has_observations(result, expected_sql, expected_error):
        if (not isinstance(result, dict) or result.get("exact") is not True
                or result.get("sql") != expected_sql):
            return False
        reference = result.get("reference")
        kaveon = result.get("kaveon")
        if not isinstance(reference, dict) or not isinstance(kaveon, dict):
            return False
        if any("client_error" in value or "client_decode_error" in value
               for value in (reference, kaveon)):
            return False
        if expected_error is not None:
            if not expected_error_matches(reference.get("error"), expected_error):
                return False
        elif "error" in reference:
            return False
        if "error" in reference or "error" in kaveon:
            observations_are_well_formed = (
                isinstance(reference.get("error"), dict)
                and isinstance(kaveon.get("error"), dict)
            )
        else:
            observations_are_well_formed = (
                isinstance(reference.get("columns"), list)
                and isinstance(kaveon.get("columns"), list)
                and isinstance(reference.get("rows"), list)
                and isinstance(kaveon.get("rows"), list)
            )
        return observations_are_well_formed and results_match(reference, kaveon)

    def has_case_observations(name, expected):
        result = cases.get(name)
        if not isinstance(result, dict):
            return False
        return has_observations(result, expected["sql"], expected.get("expected_error"))

    failed_cases = sorted(
        name for name, expected in expected_by_name.items()
        if not has_case_observations(name, expected)
    )
    summary = report.get("summary")
    expected_total = len(expected_cases)
    if (not isinstance(summary, dict)
            or summary.get("total") != expected_total
            or summary.get("passed") != expected_total
            or summary.get("failed") != 0
            or failed_cases):
        raise RuntimeError(
            f"Trino DB-API client contract failed: "
            f"{(summary or {}).get('passed', 0)}/{(summary or {}).get('total', 0)} exact "
            f"for {expected_total} cases; failed={','.join(failed_cases[:8]) or 'summary mismatch'}."
        )


def run_aks_trino_client_contract(kube, trino_coordinator, trino_worker, output, *,
                                  worker_count=2, kaveon_catalog=None, kaveon_schema=None,
                                  before_contract=None):
    """Run the pinned Trino DB-API value/schema contract from inside AKS."""
    original_coordinator_replicas = desired(kube.statefulset(trino_coordinator))
    original_worker_replicas = desired(kube.statefulset(trino_worker))
    contract_worker_replicas = max(1, worker_count)
    report_path = Path(output).with_name(Path(output).stem + "-client-contract.json")
    command = [
        sys.executable, "/qualification/trino_client_contract.py",
        "--kaveon", os.environ["KAVEON_URL"],
        "--trino", os.environ["TRINO_URL"],
        "--allow-remote-endpoints",
        "--kaveon-token-file", "/auth/security.json",
        "--trino-password-file", "/trino-auth/client-password",
        "--kaveon-ca", "/tls/ca.crt",
        "--trino-ca", "/trino-tls/ca.crt",
        "--expected-reference-version", os.environ.get("TRINO_REFERENCE_VERSION", "483"),
        "--kaveon-image-digest", os.environ["KAVEON_EXPECTED_IMAGE_DIGEST"],
        "--output", str(report_path),
    ]
    if bool(kaveon_catalog) != bool(kaveon_schema):
        raise ValueError("Kaveon DB-API default catalog and schema must be supplied together.")
    if kaveon_catalog:
        command.extend(["--kaveon-catalog", kaveon_catalog,
                        "--kaveon-schema", kaveon_schema])
    try:
        if original_coordinator_replicas == 0:
            kube.scale(trino_coordinator, 1)
            kube.wait_ready(trino_coordinator, 1)
        # This coordinator sets node-scheduler.include-coordinator=false.
        # The client contract therefore needs workers even for VALUES SQL;
        # starting only the coordinator leaves every case queued.
        if original_worker_replicas < contract_worker_replicas:
            kube.scale(trino_worker, contract_worker_replicas)
            kube.wait_ready(trino_worker, contract_worker_replicas)
        if before_contract is not None:
            # A fresh benchmark Engine has no catalog until the comparison
            # runner registers its fixture. Do that before /ready is checked;
            # otherwise the value-only client contract fails on an empty
            # deployment even though the Engine and its SQL path are healthy.
            before_contract()
        completed = subprocess.run(command, capture_output=True, text=True, timeout=900, check=False)
        if not report_path.is_file():
            # Keep the child diagnostic in the private qualification report.
            # Without it, an argparse/network failure is reduced to exit 2,
            # which makes an expensive AKS retry guesswork.
            diagnostic = (completed.stderr or completed.stdout or "").strip()
            diagnostic = re.sub(r"(?i)(bearer|basic)\s+\S+", r"\1 [redacted]", diagnostic)
            diagnostic = diagnostic[-3000:]
            raise RuntimeError(
                "Trino DB-API client contract did not produce a report "
                f"(exit {completed.returncode}): {diagnostic or 'no child diagnostic'}"
            )
        report = json.loads(report_path.read_text(encoding="utf-8"))
        if completed.returncode != 0:
            raise RuntimeError(
                f"Trino DB-API client contract process failed with exit {completed.returncode}."
            )
        if report.get("endpoint_scope") != "remote-https":
            raise RuntimeError("Trino DB-API client contract did not use remote HTTPS endpoints.")
        report["deployment_environment"] = "AKS"
        report["execution_attestation"] = {
            "runner": "aks_distributed_compare",
            "endpoint_scope": "in-cluster-service-dns",
        }
        validate_trino_client_contract_report(
            report,
            expected_image_digest=os.environ["KAVEON_EXPECTED_IMAGE_DIGEST"],
            expected_reference_version=os.environ.get("TRINO_REFERENCE_VERSION", "483"),
        )
        return report
    finally:
        if original_worker_replicas < contract_worker_replicas:
            kube.scale(trino_worker, original_worker_replicas)
            kube.wait_ready(trino_worker, original_worker_replicas)
            if original_worker_replicas == 0:
                kube.wait_pods_gone(trino_worker)
        if original_coordinator_replicas == 0:
            kube.scale(trino_coordinator, original_coordinator_replicas)
            kube.wait_ready(trino_coordinator, original_coordinator_replicas)
            if original_coordinator_replicas == 0:
                kube.wait_pods_gone(trino_coordinator)


def validate_isolated_targets(names, production_names):
    """Refuse to lease any StatefulSet that belongs to the live Kaveon release."""
    for role in ("coordinator", "worker"):
        target = names[f"kaveon_{role}"]
        production = production_names[role]
        if target == production:
            raise RuntimeError(
                f"refusing benchmark: Kaveon {role} target {target!r} is the production StatefulSet"
            )
        if "benchmark" not in target.lower():
            raise RuntimeError(
                f"refusing benchmark: isolated Kaveon {role} StatefulSet must be explicitly named with 'benchmark'"
            )


def production_state(kube, production_names):
    """Capture immutable identity and desired/running state without mutating production."""
    snapshot = {}
    for role, name in production_names.items():
        item = kube.statefulset(name)
        spec = item.get("spec", {})
        status = item.get("status", {})
        expected = spec.get("replicas", 0)
        ready = status.get("readyReplicas", 0)
        if ready != expected:
            raise RuntimeError(
                f"production Kaveon {role} {name} is not fully Ready ({ready}/{expected}); refusing benchmark"
            )
        snapshot[role] = {
            "name": name,
            "uid": (item.get("metadata") or {}).get("uid"),
            "generation": (item.get("metadata") or {}).get("generation"),
            "replicas": expected,
            "ready_replicas": ready,
            "template_sha256": hashlib.sha256(
                json.dumps(spec.get("template"), sort_keys=True, separators=(",", ":")).encode()
            ).hexdigest(),
        }
    return snapshot


def active_query_ids(records):
    return sorted(
        record.get("id") for record in records
        if isinstance(record, dict)
        and str(record.get("state", "")).upper() in {"QUEUED", "RUNNING"}
        and record.get("id")
    )


class ProductionLoadGuard:
    """Fail closed if live Kaveon queries overlap a benchmark phase."""

    def __init__(self):
        self.url = os.environ["PRODUCTION_KAVEON_URL"].rstrip("/")
        security = json.loads(Path("/production-auth/security.json").read_text())
        principals = security.get("principals") or []
        admin = next((item for item in principals if item.get("role") == "admin" and item.get("token")), None)
        if not admin:
            raise RuntimeError("production query guard requires a mounted admin principal")
        self.headers = {"Authorization": "Bearer " + admin["token"]}
        self.context = ssl.create_default_context(cafile="/production-tls/ca.crt")

    def assert_idle(self):
        _, _, records = http("GET", self.url + "/v1/query?active_only=true", self.headers,
                             context=self.context)
        if not isinstance(records, list) or any(
            not isinstance(record, dict) or not isinstance(record.get("id"), str)
            or not isinstance(record.get("state"), str)
            for record in records
        ):
            raise RuntimeError("production query guard received an invalid query-history response")
        if len(records) >= 100:
            raise RuntimeError(
                "production active-query response reached its limit; refusing to assume idle"
            )
        active = active_query_ids(records)
        if active:
            raise RuntimeError(f"production Engine has active queries: {active}")
        return {"active_queries": 0}


def validate_topology(kube, names, worker_count, expected_kaveon_digest):
    objects = {key: kube.statefulset(name) for key, name in names.items()}
    checks = {
        "initial_kaveon_topology": desired(objects["kaveon_coordinator"]) == 1 and desired(objects["kaveon_worker"]) == worker_count,
        "initial_trino_scaled_to_zero": desired(objects["trino_coordinator"]) == 0 and desired(objects["trino_worker"]) == 0,
        "coordinator_resources_matched": pod_resources(objects["kaveon_coordinator"]) == pod_resources(objects["trino_coordinator"]),
        "worker_resources_matched": pod_resources(objects["kaveon_worker"]) == pod_resources(objects["trino_worker"]),
        "kaveon_image_pinned_and_expected": image(objects["kaveon_coordinator"]).endswith("@" + expected_kaveon_digest)
            and image(objects["kaveon_worker"]).endswith("@" + expected_kaveon_digest),
        "trino_image_pinned": "@sha256:" in image(objects["trino_coordinator"])
            and image(objects["trino_coordinator"]) == image(objects["trino_worker"]),
    }
    coordinator_label = os.environ.get("EXPECTED_COORDINATOR_NODE_LABEL", "workload")
    coordinator_value = os.environ.get("EXPECTED_COORDINATOR_NODE_VALUE", "kaveon-benchmark-coordinator")
    worker_label = os.environ.get("EXPECTED_WORKER_NODE_LABEL", "workload")
    worker_value = os.environ.get("EXPECTED_WORKER_NODE_VALUE", "kaveon-benchmark-worker")
    checks["coordinators_require_benchmark_nodes"] = all(
        (objects[key]["spec"]["template"]["spec"].get("nodeSelector") or {}).get(coordinator_label) == coordinator_value
        for key in ("kaveon_coordinator", "trino_coordinator")
    )
    checks["workers_require_benchmark_nodes"] = all(
        (objects[key]["spec"]["template"]["spec"].get("nodeSelector") or {}).get(worker_label) == worker_value
        for key in ("kaveon_worker", "trino_worker")
    )
    nodes = kube.nodes()
    system = [node for node in nodes if node["metadata"].get("labels", {}).get("kubernetes.azure.com/agentpool") == "system"]
    coordinator_nodes = [node for node in nodes if node["metadata"].get("labels", {}).get(coordinator_label) == coordinator_value]
    workers = [node for node in nodes if node["metadata"].get("labels", {}).get(worker_label) == worker_value]
    system_skus = {node["metadata"].get("labels", {}).get("node.kubernetes.io/instance-type") for node in system}
    coordinator_skus = {node["metadata"].get("labels", {}).get("node.kubernetes.io/instance-type") for node in coordinator_nodes}
    worker_skus = {node["metadata"].get("labels", {}).get("node.kubernetes.io/instance-type") for node in workers}

    def ready(node):
        return any(condition.get("type") == "Ready" and condition.get("status") == "True"
                   for condition in (node.get("status") or {}).get("conditions") or [])

    ready_system = [node for node in system if ready(node)]
    ready_coordinators = [node for node in coordinator_nodes if ready(node)]
    ready_workers = [node for node in workers if ready(node)]
    checks["system_pool_present"] = bool(system)
    checks["system_pool_ready"] = len(ready_system) >= 1
    checks["benchmark_coordinator_node_present"] = bool(coordinator_nodes)
    checks["benchmark_coordinator_ready"] = len(ready_coordinators) == 1
    checks["worker_nodes_match_declared_topology"] = len(workers) == worker_count
    checks["worker_nodes_ready_match_declared_topology"] = len(ready_workers) == worker_count
    checks["worker_pool_uses_one_known_sku"] = len(worker_skus) == 1 and None not in worker_skus
    checks["coordinator_pool_uses_one_known_sku"] = len(coordinator_skus) == 1 and None not in coordinator_skus
    checks["system_pool_uses_one_known_sku"] = len(system_skus) == 1 and None not in system_skus
    failed = [name for name, passed in checks.items() if not passed]
    if failed:
        raise RuntimeError("topology preflight failed: " + ", ".join(failed))
    node_details = [{"name": node["metadata"]["name"], "instance_type": node["metadata"].get("labels", {}).get("node.kubernetes.io/instance-type"),
                     "os_image": node.get("status", {}).get("nodeInfo", {}).get("osImage"),
                     "kernel": node.get("status", {}).get("nodeInfo", {}).get("kernelVersion"),
                     "container_runtime": node.get("status", {}).get("nodeInfo", {}).get("containerRuntimeVersion"),
                     "kubelet": node.get("status", {}).get("nodeInfo", {}).get("kubeletVersion")} for node in system + coordinator_nodes + workers]
    return {"checks": checks, "system_node_skus": sorted(system_skus),
            "coordinator_node_skus": sorted(coordinator_skus), "worker_node_skus": sorted(worker_skus), "nodes": node_details,
            "system_node_count": len(system), "coordinator_node_count": len(coordinator_nodes),
            "worker_node_count": len(workers),
            "resources": {key: pod_resources(value) for key, value in objects.items()},
            "images": {key: image(value) for key, value in objects.items()}}


def active_worker_nodes(kube, statefulset_name, worker_count, excluded_statefulsets=()):
    """Return active worker placement and stable non-engine co-tenants.

    Both benchmark engines share the same worker nodes during the lease.  The
    inactive engine's StatefulSet is expected to have zero replicas, but a
    terminating pod can still be visible while the active engine is being
    brought up.  Exclude both engine StatefulSets so the co-tenant baseline
    measures unrelated workloads only.
    """
    excluded_statefulsets = set(excluded_statefulsets) | {statefulset_name}
    pods = [pod for pod in kube.pods() if pod["metadata"].get("namespace") == kube.namespace
            and any(owner.get("kind") == "StatefulSet" and owner.get("name") == statefulset_name
                    for owner in pod["metadata"].get("ownerReferences", []))]
    ready = [pod for pod in pods if pod.get("status", {}).get("phase") == "Running"
             and any(condition.get("type") == "Ready" and condition.get("status") == "True"
                     for condition in pod.get("status", {}).get("conditions", []))]
    nodes = [pod.get("spec", {}).get("nodeName") for pod in ready]
    if len(ready) != worker_count or len(set(nodes)) != worker_count or None in nodes:
        raise RuntimeError(f"{statefulset_name} workers are not Ready on {worker_count} distinct nodes")
    allowed = {pod["metadata"]["uid"] for pod in ready}
    contenders = []
    placements = []
    for pod in kube.pods():
        if pod.get("spec", {}).get("nodeName") not in nodes or pod["metadata"].get("uid") in allowed:
            continue
        owners = pod["metadata"].get("ownerReferences", [])
        phase = pod.get("status", {}).get("phase")
        if phase in {"Succeeded", "Failed"} or any(owner.get("kind") == "DaemonSet" for owner in owners):
            continue
        # Jobs are intentionally ephemeral (catalog archives, freshness sweeps,
        # and other maintenance work).  Including their pod names in the
        # co-tenant baseline makes an otherwise valid engine comparison fail
        # when a scheduled job starts or finishes between phases.
        if any(owner.get("kind") in {"Job", "CronJob"} for owner in owners):
            continue
        # AKS command invoke creates short-lived, unowned pods in the
        # platform-managed aks-command namespace.  They can appear on a
        # worker between the Trino and Kaveon phases without changing the
        # workload's co-tenancy.  Treat that namespace like the other
        # benchmark-control jobs rather than using its volatile pod name as
        # a topology identity.
        if pod.get("metadata", {}).get("namespace") == "aks-command":
            continue
        # The benchmark namespace's API and portal Deployments may roll during
        # a long run. Their ReplicaSet pod names are implementation details,
        # not compute co-tenants; ignoring them prevents unrelated rollouts
        # from invalidating an otherwise stable node lease.
        if (pod.get("metadata", {}).get("namespace") == kube.namespace
                and any(owner.get("kind") == "ReplicaSet" for owner in owners)):
            continue
        if any(owner.get("kind") == "StatefulSet" and owner.get("name") in excluded_statefulsets
               for owner in owners):
            continue
        metadata = pod.get("metadata", {})
        controller = next((owner for owner in owners if owner.get("controller")), None)
        if controller:
            # Pod names include rollout hashes and restart-generated suffixes.
            # They are not stable topology identities and caused long runs to
            # fail when a system deployment recreated an otherwise identical
            # co-tenant between two engine phases.
            identity = f"{controller.get('kind')}/{controller.get('name')}"
        else:
            labels = metadata.get("labels") or {}
            stable = next((labels.get(key) for key in (
                "app.kubernetes.io/name", "k8s-app", "app", "component"
            ) if labels.get(key)), metadata.get("name"))
            identity = f"pod/{stable}"
        stable_identity = f"{metadata.get('namespace')}/{identity}"
        contenders.append(stable_identity)
        placements.append(f"{pod.get('spec', {}).get('nodeName')}/{stable_identity}")
    image_ids = sorted({status.get("imageID") for pod in ready for status in pod.get("status", {}).get("containerStatuses", [])
                        if status.get("imageID")})
    if not image_ids or not all("sha256:" in value for value in image_ids):
        raise RuntimeError(f"{statefulset_name} runtime image digest was not reported")
    return {"nodes": sorted(nodes), "worker_image_ids": image_ids,
            "co_tenants": sorted(contenders), "co_tenant_placements": sorted(placements)}


def workload_identity_token():
    external_client = os.environ.get("KAVEON_EXTERNAL_LAKE_CLIENT_ID")
    external_tenant = os.environ.get("KAVEON_EXTERNAL_LAKE_TENANT_ID")
    if bool(external_client) != bool(external_tenant):
        raise RuntimeError(
            "KAVEON_EXTERNAL_LAKE_CLIENT_ID and KAVEON_EXTERNAL_LAKE_TENANT_ID must be set together"
        )
    # The Engine may read a lake in a different Entra tenant from the AKS
    # cluster. Exchange the projected service-account assertion for that
    # external lake identity when configured; otherwise use the cluster's
    # ordinary workload identity.
    tenant = external_tenant or os.environ["AZURE_TENANT_ID"]
    client = external_client or os.environ["AZURE_CLIENT_ID"]
    assertion = Path(os.environ["AZURE_FEDERATED_TOKEN_FILE"]).read_text().strip()
    form = urlencode({"client_id": client, "scope": "https://storage.azure.com/.default",
                      "client_assertion": assertion, "client_assertion_type": "urn:ietf:params:oauth:client-assertion-type:jwt-bearer",
                      "grant_type": "client_credentials"}).encode()
    return http("POST", f"https://login.microsoftonline.com/{tenant}/oauth2/v2.0/token",
                {"Content-Type": "application/x-www-form-urlencoded"}, form)[2]["access_token"]


def verify_blobs(manifest):
    dataset = manifest["dataset"]
    token = workload_identity_token()
    storage_headers = {
        "Authorization": "Bearer " + token,
        "x-ms-date": format_datetime(datetime.now(timezone.utc), usegmt=True),
        "x-ms-version": "2023-11-03",
    }
    verified = []
    for item in dataset["objects"]:
        path = quote(item["path"], safe="/")
        url = f"https://{dataset['account']}.blob.core.windows.net/{dataset['container']}/{path}"
        status, headers, _ = http("HEAD", url, storage_headers)
        normalized = {key.lower(): value for key, value in headers.items()}
        length = normalized.get("content-length")
        remote_md5 = normalized.get("content-md5") or None
        if (status != 200 or length is None or not length.isdigit()
                or int(length) != item["bytes"]
                or (remote_md5 is not None and remote_md5 != item["content_md5"])):
            raise RuntimeError(f"blob identity mismatch for {item['path']}")
        remote_sha256 = normalized.get("x-ms-meta-sha256")
        if remote_sha256 is not None:
            if remote_sha256.lower() != item["sha256"].lower():
                raise RuntimeError(f"blob identity mismatch for {item['path']}")
            sha256_check = "matched object SHA-256 metadata"
        else:
            # Older published snapshots have Azure Content-MD5 and exact
            # lengths, but no SHA-256 metadata. Stream their bytes once so the
            # comparison still proves the immutable local manifest identity.
            request = Request(url, headers={
                "Authorization": "Bearer " + token,
                "x-ms-date": format_datetime(datetime.now(timezone.utc), usegmt=True),
                "x-ms-version": "2023-11-03",
            }, method="GET")
            digest = hashlib.sha256()
            byte_count = 0
            try:
                with urlopen(request, timeout=180) as response:
                    if response.status != 200:
                        raise RuntimeError(f"blob identity mismatch for {item['path']}")
                    while True:
                        chunk = response.read(1024 * 1024)
                        if not chunk:
                            break
                        digest.update(chunk)
                        byte_count += len(chunk)
            except HTTPError as error:
                raise RuntimeError(
                    f"GET {url} returned HTTP {error.code} while verifying blob identity"
                ) from error
            if byte_count != item["bytes"] or digest.hexdigest() != item["sha256"].lower():
                raise RuntimeError(f"blob identity mismatch for {item['path']}")
            sha256_check = "matched streamed object SHA-256"
        verified.append({"path": item["path"], "sha256": item["sha256"], "content_md5": item["content_md5"], "bytes": item["bytes"],
                         "remote_content_md5": remote_md5,
                         "content_md5_check": "matched" if remote_md5 is not None else "not-present; SHA-256 metadata and length matched",
                         "sha256_check": sha256_check,
                         "etag": normalized.get("etag"), "last_modified": normalized.get("last-modified")})
    return verified


class Engines:
    def __init__(self, manifest):
        self.manifest = manifest
        self.kaveon_url = os.environ["KAVEON_URL"].rstrip("/")
        self.trino_url = os.environ["TRINO_URL"].rstrip("/")
        security = json.loads(Path("/auth/security.json").read_text())
        self.kaveon_token = security["principals"][0]["token"]
        self.catalog_token = Path("/auth/catalog-token").read_text().strip()
        self.kaveon_ssl = ssl.create_default_context(cafile="/tls/ca.crt")
        self.trino_ssl = ssl.create_default_context(cafile="/trino-tls/ca.crt")
        trino_password = Path("/trino-auth/client-password").read_text().strip()
        self.trino_authorization = "Basic " + base64.b64encode(("qualification:" + trino_password).encode()).decode()
        # Keep catalog identifiers unique per qualification run.  The Engine
        # intentionally rejects a conflicting immutable definition; reusing a
        # deterministic manifest-only id after a failed/restarted run can
        # encounter the prior run's definition during cleanup or recovery.
        # Include the run id while retaining a stable manifest-derived prefix.
        run_id = os.environ.get("RUN_ID", "")
        suffix = hashlib.sha256(
            (manifest["manifest_payload_sha256"] + ":" + run_id).encode()
        ).hexdigest()[:12]
        self.catalog_id, self.schema_id = "bench-" + suffix, "bench-schema-" + suffix
        self.catalog, self.schema = "bench_" + suffix, "data"
        table = (manifest.get("dataset") or {}).get("table")
        if isinstance(table, dict):
            self.schema = table.get("schema") or self.schema

    def krequest(self, method, path, body=None, catalog=False):
        token = self.catalog_token if catalog else self.kaveon_token
        headers = {"Authorization": "Bearer " + token, "Content-Type": "application/json"}
        if catalog:
            headers["x-kaveon-actor"] = "aks-benchmark-runner"
        url = path if path.startswith("http://") or path.startswith("https://") else self.kaveon_url + path
        return http(method, url, headers, body, self.kaveon_ssl)[2]

    def kaveon_query(self, sql, evidence=False, return_details=False):
        # The result cache is bypassed: a measured execution is always the Engine's.
        started = time.perf_counter()
        result = self.krequest("POST", "/v1/statement", {"query": sql, "catalog": self.catalog,
                               "schema": self.schema, "result_delivery": "paged",
                               "settings": {"result_cache": False}})
        if result.get("error") or result.get("state") != "FINISHED":
            raise RuntimeError(str(result))
        rows = result.get("data") or []
        next_uri = result.get("next_uri")
        while next_uri:
            page = self.krequest("GET", next_uri)
            rows.extend(page.get("data") or [])
            next_uri = page.get("next_uri")
        # Match Trino's measured boundary: submit the query and receive every
        # result page. Evidence lookups and query-record cleanup are harness
        # work, not user-visible query latency.
        elapsed_ms = (time.perf_counter() - started) * 1000
        stages = None
        if evidence:
            history = self.krequest("GET", "/v1/query/" + result["id"])
            stages = history.get("stages") or []
        if return_details:
            return rows, stages, elapsed_ms, result["id"]
        self.krequest("DELETE", "/v1/query/" + result["id"])
        return (rows, stages) if evidence else rows

    def cleanup_query(self, engine, query_id):
        if engine == "kaveon" and query_id:
            try:
                self.krequest("DELETE", "/v1/query/" + query_id)
            except RuntimeError as error:
                # A completed paged query may expire or be removed after its
                # last page is consumed. DELETE is cleanup, so an already
                # absent record is the desired final state.
                if "returned HTTP 404" not in str(error):
                    raise

    def trino_query(self, sql, return_evidence=False):
        headers = {"X-Trino-User": "qualification", "X-Trino-Catalog": "lake", "X-Trino-Schema": self.catalog,
                   "Content-Type": "text/plain; charset=utf-8", "Authorization": self.trino_authorization}
        _, _, page = http("POST", self.trino_url + "/v1/statement", headers, sql.encode(), self.trino_ssl)
        rows = []
        query_id = page.get("id")
        statement_stats = page.get("stats")
        while True:
            if page.get("error"):
                raise RuntimeError(str(page["error"]))
            rows.extend(page.get("data") or [])
            if not page.get("nextUri"):
                metrics = None
                if isinstance(statement_stats, dict):
                    metrics = {key: statement_stats[key] for key in TRINO_STATEMENT_METRIC_FIELDS
                               if key in statement_stats}
                return (rows, metrics, query_id) if return_evidence else rows
            next_uri = page["nextUri"]
            _, _, page = http("GET", next_uri, headers, context=self.trino_ssl)
            query_id = query_id or page.get("id")
            if isinstance(page.get("stats"), dict):
                statement_stats = page["stats"]

    def bootstrap_kaveon(self):
        dataset = self.manifest["dataset"]
        catalog = {"id": self.catalog_id, "name": self.catalog, "revision": 1, "adapter": "Native",
                   "storage": {"AdlsGen2": {"account": dataset["account"], "container": dataset["container"],
                                              "root_path": dataset["prefix"]}},
                   "credential": {"kind": "WorkloadIdentity", "reference": os.environ["KAVEON_WORKLOAD_IDENTITY_REFERENCE"]},
                   "lifecycle": "Draft"}
        schema = {"id": self.schema_id, "catalog_id": self.catalog_id, "name": self.schema, "revision": 1, "lifecycle": "Draft"}
        self._ensure_kaveon("/v1/catalog/definitions", f"/v1/catalog/definitions/{self.catalog_id}", catalog)
        self._ensure_kaveon(f"/v1/catalog/definitions/{self.catalog_id}/schemas", f"/v1/catalog/schemas/{self.schema_id}", schema)
        declared = dataset.get("table")
        if isinstance(declared, dict):
            tables = [declared]
        else:
            tables = [
                {"name": "events", "location": "events/data.parquet", "format": "Parquet",
                 "columns": [{"name": name, "data_type": "Int64", "nullable": True}
                             for name in ("event_id", "customer_id", "category", "amount")]},
                {"name": "customers", "location": "customers/data.parquet", "format": "Parquet",
                 "columns": [{"name": "customer_id", "data_type": "Int64", "nullable": True}]},
            ]
        for table in tables:
            table_id = f"{self.catalog_id}-{table['name']}"
            # sql_type is a benchmark-manifest annotation used by SQL corpus
            # generation, not a persisted Kaveon catalog column field. The
            # catalog API canonicalizes columns to name/data_type/nullable;
            # sending sql_type here makes a second idempotent bootstrap look
            # like an immutable-definition conflict after the API has stored
            # the first copy.
            catalog_columns = [
                {key: column[key] for key in ("name", "data_type", "nullable") if key in column}
                for column in table["columns"]
            ]
            value = {"id": table_id, "schema_id": self.schema_id, "name": table["name"], "revision": 1,
                     "location": table["location"], "access": "Shortcut", "format": table.get("format", "Parquet"),
                     "columns": catalog_columns, "lifecycle": "Draft"}
            self._ensure_kaveon(f"/v1/catalog/schemas/{self.schema_id}/tables", f"/v1/catalog/tables/{table_id}", value)

    def _ensure_kaveon(self, collection, item, value):
        try:
            self.krequest("POST", collection, value, catalog=True)
            active = dict(value, revision=2, lifecycle="Active")
            headers = {"Authorization": "Bearer " + self.catalog_token, "Content-Type": "application/json",
                       "x-kaveon-actor": "aks-benchmark-runner", "If-Match": "1"}
            http("PUT", self.kaveon_url + item, headers, active, self.kaveon_ssl)
        except RuntimeError as error:
            duplicate = "HTTP 409" in str(error) or (
                "HTTP 400" in str(error) and "UNIQUE constraint failed" in str(error)
            )
            if not duplicate:
                raise
            existing = self.krequest("GET", item)
            # The catalog service owns revision/lifecycle metadata and may
            # advance the revision when a definition is re-observed after an
            # engine restart.  Compare the submitted definition fields and
            # require an active revision, while ignoring service metadata.
            managed = {"revision", "lifecycle"}
            if any(
                existing.get(key) != expected
                for key, expected in value.items()
                if key not in managed
            ):
                raise RuntimeError(f"existing Kaveon catalog object disagrees at {item}") from error

    def wait_trino_authenticators(self, timeout=180):
        """Trino's HTTP listener answers before its password authenticators are
        loaded; a statement in that gap fails with HTTP 500 rather than 401.
        Wait for the first authenticated statement to be judged at all."""
        deadline = time.monotonic() + timeout
        while True:
            try:
                self.trino_query("SELECT 1")
                return
            except RuntimeError as error:
                if "authenticators were not loaded" not in str(error) or time.monotonic() >= deadline:
                    raise
            time.sleep(3)

    def bootstrap_trino(self):
        dataset = self.manifest["dataset"]
        self.wait_trino_authenticators()
        self.trino_query(f"CREATE SCHEMA IF NOT EXISTS lake.{self.catalog}")
        root = f"abfss://{dataset['container']}@{dataset['account']}.dfs.core.windows.net/{dataset['prefix']}"
        declared = dataset.get("table")
        if isinstance(declared, dict):
            tables = [(declared["name"], declared["location"])]
        else:
            tables = [("events", "events"), ("customers", "customers")]
        for table, location in tables:
            self.trino_query(
                "CALL lake.system.register_table("
                f"schema_name => '{self.catalog}', table_name => '{table}', "
                f"table_location => '{root}/{location}')"
            )

    def wait_workers(self, engine, count, timeout=300):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            try:
                if engine == "kaveon":
                    cluster = self.krequest("GET", "/v1/cluster")
                    if cluster.get("active_workers") == count and cluster.get("compatible_workers") == count:
                        return
                elif self.trino_query("SELECT COUNT(*) FROM system.runtime.nodes WHERE state = 'active'") == [[count + 1]]:
                    return
            except Exception:
                pass
            time.sleep(3)
        raise TimeoutError(f"{engine} did not report {count} active workers")

    def query(self, engine, sql):
        if engine == "kaveon":
            return self.kaveon_query(self.query_sql(engine, sql))
        return self.trino_query(self.query_sql(engine, sql))

    def query_sql(self, engine, sql):
        """Map the manifest's stable source name into the run's isolated schema."""
        table = (getattr(self, "manifest", {}).get("dataset") or {}).get("table")
        if engine == "trino" and isinstance(table, dict):
            source = f"{table.get('schema', self.schema)}.{table['name']}"
            target = f"{self.catalog}.{table['name']}"
            return re.sub(rf"(?i)(?<![A-Za-z0-9_]){re.escape(source)}(?![A-Za-z0-9_])", target, sql)
        return sql

    def query_with_evidence(self, engine, sql, collect_evidence=True):
        sql = self.query_sql(engine, sql)
        if engine == "kaveon":
            return self.kaveon_query(sql, evidence=collect_evidence, return_details=True)
        started = time.perf_counter()
        rows, metrics, query_id = self.trino_query(sql, return_evidence=True)
        return rows, metrics, (time.perf_counter() - started) * 1000, query_id

    def unauthenticated_rejected(self, engine):
        try:
            if engine == "kaveon":
                http("POST", self.kaveon_url + "/v1/statement", {"Content-Type": "application/json"},
                     {"query": "SELECT 1"}, self.kaveon_ssl)
            else:
                headers = {"X-Trino-User": "qualification", "Content-Type": "text/plain; charset=utf-8"}
                http("POST", self.trino_url + "/v1/statement", headers, b"SELECT 1", self.trino_ssl)
        except RuntimeError as error:
            return "HTTP 401" in str(error)
        return False


def percentile(samples, fraction):
    ordered = sorted(samples)
    return ordered[math.ceil(len(ordered) * fraction) - 1]


def evaluate_performance_target(workload, cases, throughput, policy):
    """Separate workload correctness from an actual measured performance win."""
    qps_ratio = throughput.get("kaveon_over_trino")
    ratio_is_number = isinstance(qps_ratio, (int, float)) and not isinstance(qps_ratio, bool)
    if workload != "existing-504m-delta":
        target = policy.get("target_ratio", 0)
        target_met = (throughput.get("passed") is True and ratio_is_number
                      and qps_ratio >= target)
        return {
            "scope": workload,
            "criterion": "successful exact-result QPS meets the frozen workload ratio",
            "target_ratio": target,
            "observed_qps_ratio": qps_ratio,
            "target_met": target_met,
        }

    required_samples = policy["rounds"] * policy["repetitions_per_round"]
    names = [case.get("name") for case in cases if isinstance(case, dict)]
    complete_corpus = len(names) == len(SCALE_504M_QUERY_IDS) and set(names) == SCALE_504M_QUERY_IDS
    per_query = []
    for case in cases:
        if not isinstance(case, dict):
            continue
        kaveon = case.get("kaveon_ms") or []
        trino = case.get("trino_ms") or []
        enough_samples = len(kaveon) >= required_samples and len(trino) >= required_samples
        if enough_samples:
            kaveon_p50, trino_p50 = statistics.median(kaveon), statistics.median(trino)
            kaveon_p95, trino_p95 = percentile(kaveon, 0.95), percentile(trino, 0.95)
        else:
            kaveon_p50 = trino_p50 = kaveon_p95 = trino_p95 = None
        per_query.append({
            "name": case.get("name"),
            "exact_results": case.get("passed") is True,
            "samples_per_engine": {"kaveon": len(kaveon), "trino": len(trino)},
            "minimum_samples_per_engine": required_samples,
            "median_ms": {"kaveon": kaveon_p50, "trino": trino_p50},
            "p95_ms": {"kaveon": kaveon_p95, "trino": trino_p95},
            "median_win": enough_samples and kaveon_p50 < trino_p50,
            "p95_win": enough_samples and kaveon_p95 < trino_p95,
        })
    all_median_wins = complete_corpus and all(item["median_win"] for item in per_query)
    all_p95_wins = complete_corpus and all(item["p95_win"] for item in per_query)
    throughput_win = (throughput.get("passed") is True and ratio_is_number
                      and qps_ratio > policy["target_ratio"])
    return {
        "scope": "existing 504M-row Delta corpus only",
        "criterion": "all declared queries beat Trino at median and p95 latency, and exact-result corpus QPS is strictly higher",
        "required_latency_samples_per_query_per_engine": required_samples,
        "target_ratio": policy["target_ratio"],
        "observed_qps_ratio": qps_ratio,
        "complete_query_corpus": complete_corpus,
        "all_query_median_latency_wins": all_median_wins,
        "all_query_p95_latency_wins": all_p95_wins,
        "throughput_strictly_higher": throughput_win,
        "per_query": per_query,
        "target_met": (throughput.get("passed") is True and all(item["exact_results"] for item in per_query)
                       and all_median_wins and all_p95_wins and throughput_win),
    }


def apply_runtime_qualification_gates(target, report, restoration_errors):
    """Keep a speed result from becoming a win when runtime evidence is invalid."""
    manifest_objects = (report.get("manifest", {}).get("dataset") or {}).get("objects") or []
    expected_objects = {
        (item.get("path"), item.get("sha256"), item.get("bytes"))
        for item in manifest_objects if isinstance(item, dict)
    }
    verified = report.get("verified_blobs") or []
    verified_objects = {
        (item.get("path"), item.get("sha256"), item.get("bytes"))
        for item in verified if isinstance(item, dict)
    }
    client = report.get("trino_client_contract") or {}
    client_summary = client.get("summary") or {}
    client_total = client_summary.get("total")
    client_exact = (
        isinstance(client_total, int) and not isinstance(client_total, bool) and client_total > 0
        and client_summary.get("passed") == client_total
        and client_summary.get("failed") == 0
        and client.get("reference_version") == "483"
        and client.get("client_version") == "0.339.0"
    )
    preflight = report.get("preflight") or {}
    preflight_checks = preflight.get("checks")
    preflight_checks_ready = (
        isinstance(preflight_checks, dict)
        and bool(preflight_checks)
        and all(value is True for value in preflight_checks.values())
    )
    # The AKS preflight producer records its individual checks but does not
    # currently emit a separate `ready` field. Older reports may contain
    # that summary, so honor it when present while still requiring every
    # emitted check to pass. A missing summary is not evidence of failure
    # when the complete non-empty check map is green.
    preflight_ready = (
        preflight.get("ready") is not False
        and (preflight.get("ready") is True or preflight_checks_ready)
        and (not isinstance(preflight_checks, dict)
             or all(value is True for value in preflight_checks.values()))
    )
    gates = {
        "comparison_completed": report.get("passed") is True,
        "preflight_ready": preflight_ready,
        "all_manifest_objects_verified": (
            bool(expected_objects)
            and len(expected_objects) == len(manifest_objects)
            and len(verified_objects) == len(verified)
            and verified_objects == expected_objects
        ),
        "stock_trino_client_contract_exact": client_exact,
        "both_services_rejected_unauthenticated_requests": report.get("security_boundaries") == {
            "kaveon": True, "trino": True,
        },
        "production_kaveon_unchanged": report.get("production_kaveon_unchanged") is True,
        "benchmark_state_restored": not restoration_errors,
    }
    result = dict(target)
    result["runtime_integrity_gates"] = gates
    result["target_met"] = result.get("target_met") is True and all(gates.values())
    return result


def summarize_successful_latencies(results, case_order):
    """Retain ordered, exact-result latency samples and per-case outcome counts."""
    expected_names = list(case_order)
    expected_set = set(expected_names)
    if len(expected_set) != len(expected_names):
        raise ValueError("case order contains duplicate names")
    if any(item.get("name") not in expected_set for item in results):
        raise ValueError("result contains a case outside the declared workload")

    summary = []
    for name in expected_names:
        matching = [item for item in results if item.get("name") == name]
        samples = [item["ms"] for item in matching if item.get("passed") is True]
        entry = {
            "name": name,
            "executions": len(matching),
            "successful": len(samples),
            "failed": len(matching) - len(samples),
            "successful_ms": samples,
        }
        if samples:
            entry["statistics"] = {
                "min_ms": min(samples),
                "p50_ms": statistics.median(samples),
                "median_ms": statistics.median(samples),
                "p95_ms": percentile(samples, 0.95),
                "p99_ms": percentile(samples, 0.99),
                "max_ms": max(samples),
            }
        summary.append(entry)
    return summary


def summarize_numeric_metrics(samples, fields):
    """Summarize retained engine counters while exposing missing measurements."""
    summary = {}
    for field in fields:
        values = [
            sample[field]
            for sample in samples
            if isinstance(sample, dict)
            and isinstance(sample.get(field), (int, float))
            and not isinstance(sample[field], bool)
            and math.isfinite(sample[field])
            and sample[field] >= 0
        ]
        entry = {
            "observations": len(values),
            "missing": len(samples) - len(values),
        }
        if values:
            entry.update({
                "min": min(values),
                "p50": statistics.median(values),
                "p95": percentile(values, 0.95),
                "max": max(values),
                "sum": sum(values),
            })
        summary[field] = entry
    return summary


def summarize_case_resources(case):
    """Expose engine counters at their native boundaries without implying $ cost."""
    stages = case.get("kaveon_execution_by_stage") or {}
    stage_values = [value for value in stages.values() if isinstance(value, dict)]
    tasks_observed = sum(value.get("tasks_observed", 0) for value in stage_values)
    tasks_with_cpu = sum(value.get("tasks_with_cpu", 0) for value in stage_values)
    cpu_us = sum(value.get("compute_cpu_us", 0) for value in stage_values)
    cpu_coverage = bool(stage_values) and tasks_observed > 0 and tasks_with_cpu == tasks_observed
    sample_count = len(case.get("kaveon_ms") or [])
    trino_stats = case.get("trino_statement_metrics") or []
    trino_summary = summarize_numeric_metrics(
        trino_stats, ("cpuTimeMillis", "peakMemoryBytes", "spilledBytes", "physicalInputBytes")
    )
    kaveon_spill = sum(value.get("spill_bytes_written", 0) for value in stage_values)
    kaveon_memory = [value["memory_peak_bytes"] for value in stage_values
                     if isinstance(value.get("memory_peak_bytes"), int)
                     and not isinstance(value.get("memory_peak_bytes"), bool)
                     and value["memory_peak_bytes"] >= 0]
    return {
        "sample_scope": "latency samples only",
        "kaveon": {
            "latency_samples": sample_count,
            "stages_observed": len(stage_values),
            "tasks_observed": tasks_observed,
            "tasks_with_cpu": tasks_with_cpu,
            "task_cpu_coverage_complete": cpu_coverage,
            "task_cpu_ms_total_observed": cpu_us / 1000 if stage_values else None,
            "task_cpu_ms_per_statement_mean": (
                cpu_us / 1000 / sample_count if cpu_coverage and sample_count else None
            ),
            "max_single_task_peak_memory_bytes": max(kaveon_memory) if kaveon_memory else None,
            "spill_bytes_written_total": kaveon_spill if stage_values else None,
        },
        "trino": {
            "latency_samples": len(trino_stats),
            "statement_statistics": trino_summary,
        },
        "interpretation": (
            "Kaveon task counters and Trino statement REST counters retain different "
            "engine accounting boundaries; these are resource-use observations, "
            "not directly billed currency cost."
        ),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--manifest", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    manifest = json.loads(args.manifest.read_text())
    validate_manifest_payload(manifest)
    args.output.parent.mkdir(parents=True, exist_ok=True)
    policy = {"worker_count": int(os.environ["WORKER_COUNT"]), "warmups": int(os.environ["WARMUPS"]),
              "repetitions_per_round": int(os.environ["REPETITIONS_PER_ROUND"]),
              "rounds": int(os.environ["THROUGHPUT_ROUNDS"]), "throughput_repeats": int(os.environ["THROUGHPUT_REPEATS"]),
              "concurrency": int(os.environ["CONCURRENCY"]), "target_ratio": float(os.environ["TARGET_RATIO"])}
    if manifest.get("workload") == "existing-504m-delta":
        fixed_policy = dict(SCALE_504M_POLICY)
    else:
        fixed_policy = {"worker_count": policy["worker_count"], "warmups": 5, "repetitions_per_round": 5,
                        "rounds": 6, "throughput_repeats": 10, "concurrency": 4, "target_ratio": 1.9}
    declared_policy = manifest.get("benchmark_policy")
    if isinstance(declared_policy, dict):
        declared_policy = {key: declared_policy.get(key) for key in fixed_policy}
        if declared_policy != fixed_policy:
            raise RuntimeError(f"manifest declares a different benchmark policy: {declared_policy}")
    if policy != fixed_policy or policy["worker_count"] < 2:
        raise RuntimeError(f"manifest workload policy mismatch: expected {fixed_policy}, received {policy}")
    queries = manifest["query_corpus"]["queries"]
    dataset = manifest["dataset"]
    if manifest.get("workload") == "existing-504m-delta":
        parquet_objects = [item for item in dataset.get("objects", []) if item.get("parquet_data")]
        if (dataset.get("kind") != "delta_504m" or dataset.get("rows") != 504_000_000
                or not isinstance(dataset.get("table"), dict)
                or dataset["table"].get("format") != "Delta"
                or set(queries) != SCALE_504M_QUERY_IDS
                or len(parquet_objects) != dataset.get("active_file_count")
                or any(not item.get("sha256") or not item.get("content_md5") or item.get("bytes", 0) <= 0
                       for item in parquet_objects)):
            raise RuntimeError("manifest does not match the verified 504M Delta comparison workload")
    elif len(queries) != 12 or dataset["rows"] < 5_000_000 or dataset["customers"] < 100_000:
        raise RuntimeError("manifest does not meet the frozen distributed publication workload")
    namespace = os.environ["BENCHMARK_NAMESPACE"]
    kube = Kubernetes(namespace)
    names = {"kaveon_coordinator": os.environ["KAVEON_COORDINATOR_STATEFULSET"],
             "kaveon_worker": os.environ["KAVEON_WORKER_STATEFULSET"],
             "trino_coordinator": os.environ["TRINO_COORDINATOR_STATEFULSET"],
             "trino_worker": os.environ["TRINO_WORKER_STATEFULSET"]}
    production_names = {
        "coordinator": os.environ.get("PRODUCTION_KAVEON_COORDINATOR_STATEFULSET", "kaveon-coordinator"),
        "worker": os.environ.get("PRODUCTION_KAVEON_WORKER_STATEFULSET", "kaveon-worker"),
    }
    validate_isolated_targets(names, production_names)
    production_before = production_state(kube, production_names)
    original = {key: desired(kube.statefulset(name)) for key, name in names.items()}
    report = {"schema_version": 1, "started_at": utcnow(), "suite": manifest["query_corpus"].get("name", "extended"),
              "workload": manifest.get("workload", "synthetic-extended"),
              "environment": "AKS isolated benchmark release",
              "production_kaveon_before": production_before,
              "production_load_observations": [],
              "workers": policy["worker_count"], "warmups_per_activation": policy["warmups"], "policy": policy, "manifest": manifest,
              "resource_measurement": {
                  "kaveon_source": "per-task execution and scan telemetry; counters are aggregated by stage for latency samples and retained per-query for throughput samples",
                  "trino_source": "terminal Trino REST statementStats captured from the final result page without an extra request",
                  "trino_fields": list(TRINO_STATEMENT_METRIC_FIELDS),
                  "trino_per_case_summary": "min, median, p95, max, sum, observation count, and missing count across exact-result latency samples; raw samples remain in each case",
                  "cloud_currency_cost": None,
                  "cloud_currency_cost_note": "AKS node SKUs and workload counters are recorded, but Azure billed cost is not inferred from shared-node runtime counters or public list prices.",
              },
              "first_sample_interpretation": "First query execution after benchmark engine activation; pod process caches start fresh, but ADLS and node-side storage-cache state is not guaranteed cold.",
              "cases": {name: {"name": name, "sql": case["sql"], "result_sha256": case["result_sha256"],
                               "kaveon_ms": [], "trino_ms": [], "first_after_activation_ms": {"kaveon": [], "trino": []},
                               "first_after_activation_metrics": {"kaveon": [], "trino": []},
                               "trino_statement_metrics": [],
                               "passed": True} for name, case in queries.items()},
              "throughput": {"kaveon": [], "trino": [], "passed": True},
              "co_tenant_baseline": None, "worker_node_baseline": None, "co_tenant_observations": [],
              "security_boundaries": {"kaveon": False, "trino": False}, "claim_evidence": False}
    phase = "preflight"
    progress_path = write_progress_checkpoint(
        args.output,
        started_at=report["started_at"],
        engine=None,
        round_index=0,
        completed_rounds=0,
        cases_completed=0,
        throughput_rounds={"kaveon": 0, "trino": 0},
    )
    try:
        report["preflight"] = validate_topology(kube, names, policy["worker_count"], os.environ["KAVEON_EXPECTED_IMAGE_DIGEST"])
        report["verified_blobs"] = verify_blobs(manifest)
        engines = Engines(manifest)
        production_load = ProductionLoadGuard()

        phase = "Trino DB-API client result/schema contract"
        report["trino_client_contract"] = run_aks_trino_client_contract(
            kube, names["trino_coordinator"], names["trino_worker"], args.output,
            worker_count=policy["worker_count"],
            kaveon_catalog=engines.catalog, kaveon_schema=engines.schema,
            before_contract=engines.bootstrap_kaveon,
        )
        phase = "distributed benchmark"

        def require_production_idle(phase_name):
            observation = production_load.assert_idle()
            observation["phase"] = phase_name
            observation["observed_at"] = utcnow()
            report["production_load_observations"].append(observation)

        def deactivate(engine):
            kube.scale(names[f"{engine}_worker"], 0)
            kube.scale(names[f"{engine}_coordinator"], 0)
            kube.wait_ready(names[f"{engine}_worker"], 0)
            kube.wait_ready(names[f"{engine}_coordinator"], 0)
            kube.wait_pods_gone(names[f"{engine}_worker"])
            kube.wait_pods_gone(names[f"{engine}_coordinator"])

        def activate(engine):
            other = "trino" if engine == "kaveon" else "kaveon"
            deactivate(other)
            kube.scale(names[f"{engine}_coordinator"], 1)
            kube.wait_ready(names[f"{engine}_coordinator"], 1)
            kube.scale(names[f"{engine}_worker"], policy["worker_count"])
            kube.wait_ready(names[f"{engine}_worker"], policy["worker_count"])
            engines.bootstrap_kaveon() if engine == "kaveon" else engines.bootstrap_trino()
            engines.wait_workers(engine, policy["worker_count"])
            if not engines.unauthenticated_rejected(engine):
                raise RuntimeError(f"{engine} accepted an unauthenticated statement")
            report["security_boundaries"][engine] = True
            runtime = active_worker_nodes(
                kube,
                names[f"{engine}_worker"],
                policy["worker_count"],
                (names["kaveon_worker"], names["trino_worker"]),
            )
            if runtime["co_tenants"]:
                raise RuntimeError(
                    f"benchmark workers share compute nodes with unrelated workloads: {runtime['co_tenants']}"
                )
            worker_nodes = sorted(runtime["nodes"])
            if report["worker_node_baseline"] is None:
                report["worker_node_baseline"] = worker_nodes
            elif worker_nodes != report["worker_node_baseline"]:
                raise RuntimeError(
                    f"worker-node placement changed before {engine} phase: "
                    f"expected {report['worker_node_baseline']}, found {worker_nodes}"
                )
            if report["co_tenant_baseline"] is None:
                report["co_tenant_baseline"] = runtime["co_tenants"]
            elif runtime["co_tenants"] != report["co_tenant_baseline"]:
                raise RuntimeError(f"worker-node co-tenant topology changed before {engine} phase")
            report["co_tenant_observations"].append(
                {"engine": engine, "worker_nodes": runtime["nodes"], "co_tenants": runtime["co_tenants"],
                 "co_tenant_placements": runtime["co_tenant_placements"]}
            )
            return runtime

        items = list(queries.items())
        for round_index in range(policy["rounds"]):
            order = ["trino", "kaveon"] if round_index % 2 == 0 else ["kaveon", "trino"]
            for engine in order:
                require_production_idle(f"before {engine} activation round {round_index + 1}")
                phase = f"{engine} activation in round {round_index + 1}"
                runtime = activate(engine)
                for warmup_index in range(policy["warmups"]):
                    for name, case in items:
                        phase = f"{engine} warmup {name} in round {round_index + 1}"
                        require_production_idle(phase)
                        actual, stages, elapsed_ms, query_id = engines.query_with_evidence(engine, case["sql"])
                        require_production_idle(f"after {phase}")
                        if len(actual) != case["result_rows"] or canonical_hash(actual) != case["result_sha256"]:
                            raise RuntimeError(f"{engine} warmup result mismatch for {name}")
                        if warmup_index == 0:
                            report["cases"][name]["first_after_activation_ms"][engine].append(elapsed_ms)
                            report["cases"][name]["first_after_activation_metrics"][engine].append(stages)
                        engines.cleanup_query(engine, query_id)
                        if warmup_index == 0:
                            completed_cold_samples = sum(
                                len(case["first_after_activation_ms"][engine])
                                for case in report["cases"].values()
                            )
                            completed_rounds = round_index * len(order) + order.index(engine)
                            write_sample_checkpoint(
                                args.output,
                                report,
                                started_at=report["started_at"],
                                engine=engine,
                                round_index=round_index + 1,
                                completed_rounds=completed_rounds,
                                cases_completed=completed_cold_samples,
                                throughput_rounds={
                                    name: len(report["throughput"][name])
                                    for name in ("kaveon", "trino")
                                },
                                phase=(
                                    f"{engine} first-after-activation {name} "
                                    f"in round {round_index + 1}"
                                ),
                            )
                for name, case in items:
                    for _ in range(policy["repetitions_per_round"]):
                        phase = f"{engine} latency sample {name} in round {round_index + 1}"
                        require_production_idle(phase)
                        actual, stages, elapsed, query_id = engines.query_with_evidence(engine, case["sql"])
                        require_production_idle(f"after {phase}")
                        if len(actual) != case["result_rows"] or canonical_hash(actual) != case["result_sha256"]:
                            report["cases"][name]["passed"] = False
                            raise RuntimeError(f"{engine} exact result mismatch for {name}")
                        report["cases"][name][engine + "_ms"].append(elapsed)
                        if engine == "kaveon":
                            merge_stage_execution(
                                report["cases"][name].setdefault("kaveon_execution_by_stage", {}),
                                stages,
                            )
                        else:
                            report["cases"][name]["trino_statement_metrics"].append(stages)
                        engines.cleanup_query(engine, query_id)
                        completed_samples = sum(
                            len(case[engine + "_ms"])
                            for case in report["cases"].values()
                        )
                        completed_rounds = round_index * len(order) + order.index(engine)
                        write_sample_checkpoint(
                            args.output,
                            report,
                            started_at=report["started_at"],
                            engine=engine,
                            round_index=round_index + 1,
                            completed_rounds=completed_rounds,
                            cases_completed=completed_samples,
                            throughput_rounds={
                                name: len(report["throughput"][name])
                                for name in ("kaveon", "trino")
                            },
                            phase=(
                                f"{engine} latency {name} sample "
                                f"{len(report['cases'][name][engine + '_ms'])} "
                                f"in round {round_index + 1}"
                            ),
                        )
                rotated = items[round_index % len(items):] + items[:round_index % len(items)]
                workload = rotated * policy["throughput_repeats"]

                phase = f"{engine} throughput round {round_index + 1}"
                completed_rounds = round_index * len(order) + order.index(engine)
                write_progress_checkpoint(
                    args.output,
                    started_at=report["started_at"],
                    engine=engine,
                    round_index=round_index + 1,
                    completed_rounds=completed_rounds,
                    cases_completed=sum(
                        len(case[engine + "_ms"]) for case in report["cases"].values()
                    ),
                    throughput_rounds={
                        name: len(report["throughput"][name])
                        for name in ("kaveon", "trino")
                    },
                    phase=phase,
                )
                started = time.perf_counter()
                with ThreadPoolExecutor(max_workers=policy["concurrency"]) as cleanup_executor:
                    def checked(item):
                        name, case = item
                        require_production_idle(f"{phase}: {name}")
                        query_started = time.perf_counter()
                        query_id = None
                        stages = None
                        admission_wait_ms = None
                        try:
                            actual, stages, elapsed_ms, query_id = engines.query_with_evidence(
                                engine, case["sql"], collect_evidence=False
                            )
                            require_production_idle(f"after {phase}: {name}")
                            # Mark completion at the user-visible boundary,
                            # before local exact-result hashing or cleanup.
                            completed_at = time.perf_counter()
                            # Keep execution counters for the report without
                            # charging the evidence lookup to query latency or
                            # throughput. Fetch them before deleting the query
                            # record; cleanup remains asynchronous so retained
                            # result pages stay below the Engine's cap.
                            if engine == "kaveon" and query_id:
                                query_record = engines.krequest("GET", "/v1/query/" + query_id)
                                stages = query_record.get("stages") or []
                                admission_wait_ms = query_admission_wait_ms(query_record)
                            cleanup = cleanup_executor.submit(
                                engines.cleanup_query, engine, query_id
                            )
                            passed = len(actual) == case["result_rows"] and canonical_hash(actual) == case["result_sha256"]
                            return {"name": name, "passed": passed, "ms": elapsed_ms,
                                    "admission_wait_ms": admission_wait_ms,
                                    "_completed_at": completed_at, "_cleanup": cleanup,
                                    "_stages": stages}
                        except Exception as error:
                            cleanup = cleanup_executor.submit(
                                engines.cleanup_query, engine, query_id
                            ) if query_id else None
                            completed_at = time.perf_counter()
                            return {"name": name, "passed": False,
                                    "ms": (completed_at - query_started) * 1000,
                                    "_completed_at": completed_at, "_cleanup": cleanup,
                                    "_stages": stages, "error": str(error)}

                    with ThreadPoolExecutor(max_workers=policy["concurrency"]) as executor:
                        results = list(executor.map(checked, workload))
                    seconds = max(item.pop("_completed_at") for item in results) - started
                    # Keep deletes concurrent with the batch so the Engine's
                    # retained-result limit is respected. Wait after the
                    # delivery window and keep cleanup out of reported QPS.
                    for item in results:
                        cleanup = item.pop("_cleanup")
                        if cleanup is not None:
                            cleanup.result()
                passed = all(item["passed"] for item in results)
                round_case_order = [name for name, _ in rotated]
                latency_by_case = summarize_successful_latencies(results, round_case_order)
                execution_by_stage = {}
                if engine == "kaveon":
                    for item in results:
                        stages = item.pop("_stages", None)
                        item["execution_by_stage"] = summarize_stage_execution(stages)
                        merge_stage_execution(execution_by_stage, stages)
                else:
                    for item in results:
                        item["execution_metrics"] = item.pop("_stages", None)
                report["throughput"]["passed"] &= passed
                report["throughput"][engine].append({"round": round_index + 1, "order": order, "seconds": seconds,
                                                       "successful_qps": sum(item["passed"] for item in results) / seconds,
                                                       "worker_nodes": runtime["nodes"], "worker_image_ids": runtime["worker_image_ids"],
                                                       "workload_order": [item["name"] for item in results],
                                                       "latency_by_case": latency_by_case,
                                                       "execution_by_stage": execution_by_stage if engine == "kaveon" else None,
                                                       "results": results})
                if not passed:
                    raise RuntimeError(f"{engine} throughput result mismatch in round {round_index + 1}")
                deactivate(engine)
                completed_rounds = round_index * len(order) + order.index(engine) + 1
                write_progress_checkpoint(
                    args.output,
                    started_at=report["started_at"],
                    engine=engine,
                    round_index=round_index + 1,
                    completed_rounds=completed_rounds,
                    cases_completed=len(report["cases"]),
                    throughput_rounds={name: len(report["throughput"][name]) for name in ("kaveon", "trino")},
                )
                write_report_checkpoint(
                    args.output,
                    report,
                    phase=f"{engine} throughput round {round_index + 1}",
                    completed_rounds=completed_rounds,
                )
        report["cases"] = list(report["cases"].values())
        for case in report["cases"]:
            for engine in ("kaveon", "trino"):
                samples = case[engine + "_ms"]
                case.setdefault("statistics", {})[engine] = {
                    "min_ms": min(samples),
                    "p50_ms": statistics.median(samples),
                    "median_ms": statistics.median(samples),
                    "p95_ms": percentile(samples, 0.95),
                    "p99_ms": percentile(samples, 0.99),
                    "max_ms": max(samples),
                }
            case["trino_resource_statistics"] = summarize_numeric_metrics(
                case["trino_statement_metrics"], TRINO_STATEMENT_METRIC_FIELDS
            )
            case["resource_use"] = summarize_case_resources(case)
        throughput = report["throughput"]
        throughput["aggregate_qps"] = {
            engine: sum(sum(result["passed"] for result in sample["results"]) for sample in throughput[engine])
            / sum(item["seconds"] for item in throughput[engine])
            for engine in ("kaveon", "trino")
        }
        throughput["kaveon_over_trino"] = throughput["aggregate_qps"]["kaveon"] / throughput["aggregate_qps"]["trino"]
        throughput["paired_round_ratios"] = [
            candidate["successful_qps"] / reference["successful_qps"] if reference["successful_qps"] else None
            for candidate, reference in zip(throughput["kaveon"], throughput["trino"], strict=True)
        ]
        throughput["latency_by_case"] = {
            engine: summarize_successful_latencies(
                [result for sample in throughput[engine] for result in sample["results"]],
                queries.keys(),
            )
            for engine in ("kaveon", "trino")
        }
        report["verification_gates"] = {
            "worker_retry": {
                "status": "evidence_required",
                "command": "python scripts/qualify-aks-fault-pressure.py --context <context> --namespace <namespace> --concurrency 4 --concurrent-rounds 3 --pressure-rounds 3 --output <report>",
                "note": "This comparison does not terminate workers; attach the separate fault-pressure report before publication.",
            },
            "aggregate_join_spill": {
                "status": "open",
                "note": "Spill operators are implemented and unit-tested locally; distributed AKS pressure, exact-result recovery, and spill cleanup remain unqualified. Keep this gate open until AKS fault-injection evidence is attached.",
            },
            "coordinator_restart_cleanup": {
                "status": "open",
                "note": "Coordinator restart cleanup must show zero retained exchange chunks.",
            },
        }
        report["passed"] = all(case["passed"] for case in report["cases"]) and throughput["passed"]
    except Exception as error:
        report["passed"] = False
        report["error"] = f"{phase}: {type(error).__name__}: {error}"
    finally:
        restoration_errors = []
        if isinstance(report.get("cases"), dict):
            report["cases"] = list(report["cases"].values())
        for key in ("trino_worker", "trino_coordinator"):
            try:
                kube.scale(names[key], original[key])
                kube.wait_ready(names[key], original[key])
            except Exception as error:
                restoration_errors.append(f"{key}: {type(error).__name__}: {error}")
        for key in ("kaveon_coordinator", "kaveon_worker"):
            try:
                kube.scale(names[key], original[key])
                kube.wait_ready(names[key], original[key])
            except Exception as error:
                restoration_errors.append(f"{key}: {type(error).__name__}: {error}")
        production_after = None
        try:
            production_after = production_state(kube, production_names)
            if production_after != production_before:
                restoration_errors.append("production Kaveon StatefulSet identity, template, or replica state changed during benchmark")
        except Exception as error:
            restoration_errors.append(f"production Kaveon verification: {type(error).__name__}: {error}")
        if restoration_errors:
            report["passed"] = False
        report["production_kaveon_after"] = production_after
        report["production_kaveon_unchanged"] = production_after == production_before
        report["restoration"] = {"requested_replicas": original, "errors": restoration_errors}
        report["performance_target"] = apply_runtime_qualification_gates(
            evaluate_performance_target(
                report.get("workload"), report.get("cases") or [],
                report.get("throughput") or {}, report.get("policy") or {},
            ),
            report,
            restoration_errors,
        )
        if isinstance(report.get("throughput"), dict):
            report["throughput"]["target_met"] = report["performance_target"]["target_met"]
        report["finished_at"] = utcnow()
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(json.dumps(report, indent=2) + "\n")
        progress = json.loads(progress_path.read_text())
        progress["state"] = "finished" if report["passed"] and not report["restoration"]["errors"] else "failed"
        progress["passed"] = bool(report["passed"] and not report["restoration"]["errors"])
        progress["updated_at"] = utcnow()
        progress_path.write_text(json.dumps(progress, indent=2) + "\n")
    print("REPORT_JSON " + json.dumps(report, separators=(",", ":")))
    print(f"passed={str(report['passed']).lower()}; output={args.output}; restored={str(not report['restoration']['errors']).lower()}")
    return 0 if report["passed"] and not report["restoration"]["errors"] else 2


if __name__ == "__main__":
    raise SystemExit(main())
