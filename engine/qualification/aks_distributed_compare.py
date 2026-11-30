"""Run an exclusive, resource-matched three-worker Kaveon/Trino AKS comparison."""

import argparse
import base64
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timezone
import hashlib
import json
import math
import os
from pathlib import Path
import ssl
import statistics
import time
from urllib.error import HTTPError
from urllib.parse import quote, urlencode, urljoin
from urllib.request import Request, urlopen


def utcnow():
    return datetime.now(timezone.utc).isoformat()


def write_progress_checkpoint(output, *, started_at, engine, round_index,
                              completed_rounds, cases_completed, throughput_rounds):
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
        "final_report": str(output),
    }
    temporary = progress.with_name(progress.name + ".tmp")
    temporary.write_text(json.dumps(payload, indent=2) + "\n")
    temporary.replace(progress)
    return progress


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
SCAN_SUM_FIELDS = ("object_metadata_cache_hits",)


def merge_stage_execution(target, stages):
    """Retain bounded, additive task evidence keyed by stable stage ID."""
    for stage in stages or []:
        stage_id = str(stage.get("stage_id"))
        summary = target.setdefault(stage_id, {
            "samples": 0, "tasks_observed": 0, "tasks_with_metrics": 0,
            "tasks_with_cpu": 0, "compute_cpu_us": 0,
            **{field: 0 for field in EXECUTION_SUM_FIELDS + EXECUTION_MAX_FIELDS + SCAN_SUM_FIELDS},
        })
        summary["samples"] += 1
        for task in stage.get("tasks") or []:
            summary["tasks_observed"] += 1
            scan = task.get("scan")
            for field in SCAN_SUM_FIELDS:
                # Engines predating this counter omit it. Retain those reports
                # as a measured zero while new responses preserve cache hits.
                value = scan.get(field, 0) if isinstance(scan, dict) else 0
                if isinstance(value, int) and not isinstance(value, bool) and value >= 0:
                    summary[field] += value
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
        raise RuntimeError(f"{method} {url} returned HTTP {error.code}: {detail}") from error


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
    nodes = kube.nodes()
    system = [node for node in nodes if node["metadata"].get("labels", {}).get("kubernetes.azure.com/agentpool") == "system"]
    workers = [node for node in nodes if node["metadata"].get("labels", {}).get("workload") == "kaveon-worker"]
    def ready(node):
        return any(condition.get("type") == "Ready" and condition.get("status") == "True"
                   for condition in (node.get("status") or {}).get("conditions") or [])

    ready_system = [node for node in system if ready(node)]
    ready_workers = [node for node in workers if ready(node)]
    skus = {node["metadata"].get("labels", {}).get("node.kubernetes.io/instance-type") for node in system + workers}
    # Work AKS keeps more than one system node so platform services and the
    # coordinator can be rescheduled without making a benchmark coordinator
    # compete with Studio/API. The system-pool size is recorded, not fixed.
    checks["system_pool_ready_worker_nodes_matched"] = len(ready_system) >= 1 and len(ready_workers) == worker_count
    checks["one_node_sku"] = len(skus) == 1 and None not in skus
    failed = [name for name, passed in checks.items() if not passed]
    if failed:
        raise RuntimeError("topology preflight failed: " + ", ".join(failed))
    node_details = [{"name": node["metadata"]["name"], "instance_type": node["metadata"].get("labels", {}).get("node.kubernetes.io/instance-type"),
                     "os_image": node.get("status", {}).get("nodeInfo", {}).get("osImage"),
                     "kernel": node.get("status", {}).get("nodeInfo", {}).get("kernelVersion"),
                     "container_runtime": node.get("status", {}).get("nodeInfo", {}).get("containerRuntimeVersion"),
                     "kubelet": node.get("status", {}).get("nodeInfo", {}).get("kubeletVersion")} for node in system + workers]
    return {"checks": checks, "node_skus": sorted(skus), "system_node_count": len(system),
            "worker_node_count": len(workers), "nodes": node_details,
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
    tenant = os.environ["AZURE_TENANT_ID"]
    client = os.environ["AZURE_CLIENT_ID"]
    assertion = Path(os.environ["AZURE_FEDERATED_TOKEN_FILE"]).read_text().strip()
    form = urlencode({"client_id": client, "scope": "https://storage.azure.com/.default",
                      "client_assertion": assertion, "client_assertion_type": "urn:ietf:params:oauth:client-assertion-type:jwt-bearer",
                      "grant_type": "client_credentials"}).encode()
    return http("POST", f"https://login.microsoftonline.com/{tenant}/oauth2/v2.0/token",
                {"Content-Type": "application/x-www-form-urlencoded"}, form)[2]["access_token"]


def verify_blobs(manifest):
    dataset = manifest["dataset"]
    token = workload_identity_token()
    verified = []
    for item in dataset["objects"]:
        path = quote(item["path"], safe="/")
        url = f"https://{dataset['account']}.blob.core.windows.net/{dataset['container']}/{path}"
        status, headers, _ = http("HEAD", url, {"Authorization": "Bearer " + token, "x-ms-version": "2023-11-03"})
        normalized = {key.lower(): value for key, value in headers.items()}
        if (status != 200 or normalized.get("x-ms-meta-sha256") != item["sha256"]
                or normalized.get("content-md5") != item["content_md5"] or int(normalized["content-length"]) != item["bytes"]):
            raise RuntimeError(f"blob identity mismatch for {item['path']}")
        verified.append({"path": item["path"], "sha256": item["sha256"], "content_md5": item["content_md5"], "bytes": item["bytes"],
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

    def krequest(self, method, path, body=None, catalog=False):
        token = self.catalog_token if catalog else self.kaveon_token
        headers = {"Authorization": "Bearer " + token, "Content-Type": "application/json"}
        if catalog:
            headers["x-kaveon-actor"] = "aks-benchmark-runner"
        url = path if path.startswith("http://") or path.startswith("https://") else self.kaveon_url + path
        return http(method, url, headers, body, self.kaveon_ssl)[2]

    def kaveon_query(self, sql, evidence=False):
        # The result cache is bypassed: a measured execution is always the Engine's.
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
        stages = None
        if evidence:
            history = self.krequest("GET", "/v1/query/" + result["id"])
            stages = history.get("stages") or []
        self.krequest("DELETE", "/v1/query/" + result["id"])
        return (rows, stages) if evidence else rows

    def trino_query(self, sql):
        headers = {"X-Trino-User": "qualification", "X-Trino-Catalog": "lake", "X-Trino-Schema": self.catalog,
                   "Content-Type": "text/plain; charset=utf-8", "Authorization": self.trino_authorization}
        _, _, page = http("POST", self.trino_url + "/v1/statement", headers, sql.encode(), self.trino_ssl)
        rows = []
        while True:
            if page.get("error"):
                raise RuntimeError(str(page["error"]))
            rows.extend(page.get("data") or [])
            if not page.get("nextUri"):
                return rows
            _, _, page = http("GET", page["nextUri"], headers, context=self.trino_ssl)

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
        columns = {
            "events": ["event_id", "customer_id", "category", "amount"],
            "customers": ["customer_id"],
        }
        for table, names in columns.items():
            table_id = f"{self.catalog_id}-{table}"
            value = {"id": table_id, "schema_id": self.schema_id, "name": table, "revision": 1,
                     "location": f"{table}/data.parquet", "access": "Shortcut", "format": "Parquet",
                     "columns": [{"name": name, "data_type": "Int64", "nullable": True} for name in names], "lifecycle": "Draft"}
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
        for table in ("events", "customers"):
            self.trino_query(
                "CALL lake.system.register_table("
                f"schema_name => '{self.catalog}', table_name => '{table}', "
                f"table_location => '{root}/{table}')"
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
        return self.kaveon_query(sql) if engine == "kaveon" else self.trino_query(sql)

    def query_with_evidence(self, engine, sql):
        if engine == "kaveon":
            return self.kaveon_query(sql, evidence=True)
        return self.trino_query(sql), None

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


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--manifest", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    manifest = json.loads(args.manifest.read_text())
    args.output.parent.mkdir(parents=True, exist_ok=True)
    policy = {"worker_count": int(os.environ["WORKER_COUNT"]), "warmups": int(os.environ["WARMUPS"]),
              "repetitions_per_round": int(os.environ["REPETITIONS_PER_ROUND"]),
              "rounds": int(os.environ["THROUGHPUT_ROUNDS"]), "throughput_repeats": int(os.environ["THROUGHPUT_REPEATS"]),
              "concurrency": int(os.environ["CONCURRENCY"]), "target_ratio": float(os.environ["TARGET_RATIO"])}
    if policy != {"worker_count": 3, "warmups": 5, "repetitions_per_round": 5, "rounds": 6,
                  "throughput_repeats": 10, "concurrency": 4, "target_ratio": 1.9}:
        raise RuntimeError("publication runner policy must remain 3 workers, 5 warmups, 30 samples, 6 rounds, 10 repeats, concurrency 4, target 1.90")
    queries = manifest["query_corpus"]["queries"]
    if len(queries) != 12 or manifest["dataset"]["rows"] < 5_000_000 or manifest["dataset"]["customers"] < 100_000:
        raise RuntimeError("manifest does not meet the frozen distributed publication workload")
    namespace = os.environ["BENCHMARK_NAMESPACE"]
    kube = Kubernetes(namespace)
    names = {"kaveon_coordinator": os.environ["KAVEON_COORDINATOR_STATEFULSET"],
             "kaveon_worker": os.environ["KAVEON_WORKER_STATEFULSET"],
             "trino_coordinator": os.environ["TRINO_COORDINATOR_STATEFULSET"],
             "trino_worker": os.environ["TRINO_WORKER_STATEFULSET"]}
    original = {key: desired(kube.statefulset(name)) for key, name in names.items()}
    report = {"schema_version": 1, "started_at": utcnow(), "suite": "extended", "environment": "AKS distributed matched co-tenant lease",
              "workers": 3, "warmups_per_activation": 5, "policy": policy, "manifest": manifest,
              "cases": {name: {"name": name, "sql": case["sql"], "result_sha256": case["result_sha256"],
                               "kaveon_ms": [], "trino_ms": [], "passed": True} for name, case in queries.items()},
              "throughput": {"kaveon": [], "trino": [], "passed": True},
              "co_tenant_baseline": None, "worker_node_baseline": None, "co_tenant_observations": [],
              "security_boundaries": {"kaveon": False, "trino": False}, "claim_evidence": False}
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
                runtime = activate(engine)
                for _ in range(policy["warmups"]):
                    for name, case in items:
                        actual, stages = engines.query_with_evidence(engine, case["sql"])
                        if len(actual) != case["result_rows"] or canonical_hash(actual) != case["result_sha256"]:
                            raise RuntimeError(f"{engine} warmup result mismatch for {name}")
                for name, case in items:
                    for _ in range(policy["repetitions_per_round"]):
                        started = time.perf_counter()
                        actual, stages = engines.query_with_evidence(engine, case["sql"])
                        elapsed = (time.perf_counter() - started) * 1000
                        if len(actual) != case["result_rows"] or canonical_hash(actual) != case["result_sha256"]:
                            report["cases"][name]["passed"] = False
                            raise RuntimeError(f"{engine} exact result mismatch for {name}")
                        report["cases"][name][engine + "_ms"].append(elapsed)
                        if engine == "kaveon":
                            merge_stage_execution(
                                report["cases"][name].setdefault("kaveon_execution_by_stage", {}),
                                stages,
                            )
                rotated = items[round_index % len(items):] + items[:round_index % len(items)]
                workload = rotated * policy["throughput_repeats"]

                def checked(item):
                    name, case = item
                    started = time.perf_counter()
                    try:
                        actual, stages = engines.query_with_evidence(engine, case["sql"])
                        passed = len(actual) == case["result_rows"] and canonical_hash(actual) == case["result_sha256"]
                        return {"name": name, "passed": passed, "ms": (time.perf_counter() - started) * 1000,
                                "_stages": stages}
                    except Exception as error:
                        return {"name": name, "passed": False, "ms": (time.perf_counter() - started) * 1000, "error": str(error)}

                started = time.perf_counter()
                with ThreadPoolExecutor(max_workers=policy["concurrency"]) as executor:
                    results = list(executor.map(checked, workload))
                seconds = time.perf_counter() - started
                passed = all(item["passed"] for item in results)
                round_case_order = [name for name, _ in rotated]
                latency_by_case = summarize_successful_latencies(results, round_case_order)
                execution_by_stage = {}
                if engine == "kaveon":
                    for item in results:
                        merge_stage_execution(execution_by_stage, item.pop("_stages", None))
                else:
                    for item in results:
                        item.pop("_stages", None)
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
                write_progress_checkpoint(
                    args.output,
                    started_at=report["started_at"],
                    engine=engine,
                    round_index=round_index + 1,
                    completed_rounds=round_index * len(order) + order.index(engine) + 1,
                    cases_completed=len(report["cases"]),
                    throughput_rounds={name: len(report["throughput"][name]) for name in ("kaveon", "trino")},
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
                "note": "Hash aggregate and hash join fail closed at the query memory limit and do not yet spill.",
            },
            "coordinator_restart_cleanup": {
                "status": "open",
                "note": "Coordinator restart cleanup must show zero retained exchange chunks.",
            },
        }
        throughput["target_met"] = throughput["passed"] and throughput["kaveon_over_trino"] >= policy["target_ratio"]
        report["passed"] = all(case["passed"] for case in report["cases"]) and throughput["passed"]
    except Exception as error:
        report["passed"] = False
        report["error"] = f"{type(error).__name__}: {error}"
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
        report["restoration"] = {"requested_replicas": original, "errors": restoration_errors}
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
