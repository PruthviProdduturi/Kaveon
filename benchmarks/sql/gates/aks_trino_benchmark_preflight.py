"""Read-only Azure/AKS preflight for a resource-matched cloud comparison."""

import argparse
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess

from engine.qualification.same_files import EXTENDED_QUERIES
from engine.qualification.manifest_integrity import validate_manifest_payload
from engine.qualification.aks_504m_policy import SCALE_504M_POLICY, SCALE_504M_QUERY_IDS


def dataset_checks(manifest):
    data = (manifest or {}).get("dataset") or {}
    corpus = (manifest or {}).get("query_corpus") or {}
    queries = corpus.get("queries") or {}
    if manifest.get("workload") == "existing-504m-delta":
        parquet = [item for item in data.get("objects") or [] if item.get("parquet_data")]
        table = data.get("table") or {}
        policy = manifest.get("benchmark_policy") or {}
        return {
            "scale_504m_exact_snapshot": data.get("kind") == "delta_504m" and data.get("rows") == 504_000_000
                and table.get("format") == "Delta" and bool(table.get("location"))
                and data.get("active_file_count") == len(parquet) and len(parquet) > 0
                and all(item.get("sha256") and item.get("content_md5") and item.get("bytes", 0) > 0
                        for item in parquet),
            "scale_504m_exact_corpus": set(queries) == SCALE_504M_QUERY_IDS
                and bool(corpus.get("sha256"))
                and all(item.get("sql") and item.get("result_sha256") and "result_rows" in item
                        for item in queries.values()),
            "scale_504m_fixed_policy": {key: policy.get(key) for key in SCALE_504M_POLICY}
                == SCALE_504M_POLICY,
        }
    objects = data.get("objects") or []
    return {
        "fixture_publication_size": data.get("rows", 0) >= 5_000_000 and data.get("customers", 0) >= 100_000,
        "fixture_exact_corpus": corpus.get("sha256") == hashlib.sha256(
            json.dumps(EXTENDED_QUERIES, sort_keys=True, separators=(",", ":")).encode()).hexdigest()
            and set(queries) == set(EXTENDED_QUERIES),
        "fixture_two_parquet_objects": len([item for item in objects if item.get("parquet_data")]) == 2
            and all(item.get("sha256") and item.get("content_md5") and item.get("bytes", 0) > 0
                    for item in objects),
    }


def manifest_hash_valid(manifest):
    try:
        validate_manifest_payload(manifest)
        return True
    except (TypeError, ValueError):
        return False


def run(command, timeout=120):
    try:
        completed = subprocess.run(command, capture_output=True, text=True, timeout=timeout, check=False)
        return {"returncode": completed.returncode, "stdout": completed.stdout, "stderr": completed.stderr}
    except (OSError, subprocess.SubprocessError) as error:
        return {"returncode": None, "stdout": "", "stderr": f"{type(error).__name__}: {error}"}


def parse_json(text):
    start, end = text.find("{"), text.rfind("}")
    if start < 0 or end < start:
        raise ValueError("command output did not contain a JSON object")
    return json.loads(text[start:end + 1])


def pod_resources(sts):
    return sts["spec"]["template"]["spec"]["containers"][0].get("resources") or {}


def evaluate(snapshot, manifest, expected_subscription, expected_kaveon_digest, release,
             worker_count=2, engine_release="kaveon-benchmark-engine",
             workload_identity_client_id=None):
    cluster = snapshot.get("cluster") or {}
    pools = cluster.get("agentPoolProfiles") or []
    system = [pool for pool in pools if pool.get("mode") == "System"]
    workers = [pool for pool in pools if (pool.get("nodeLabels") or {}).get("workload") == "kaveon-benchmark-worker"]
    coordinators = [pool for pool in pools if (pool.get("nodeLabels") or {}).get("workload") == "kaveon-benchmark-coordinator"]
    objects = {item["metadata"]["name"]: item for item in (snapshot.get("statefulsets") or {}).get("items", [])}
    names = {"kc": f"{engine_release}-coordinator", "kw": f"{engine_release}-worker",
             "tc": f"{release}-trino-coordinator", "tw": f"{release}-trino-worker"}
    found = all(name in objects for name in names.values())
    production = {"coordinator": objects.get("kaveon-coordinator"), "worker": objects.get("kaveon-worker")}
    production_ready = all(
        item is not None
        and item.get("spec", {}).get("replicas", 0) >= 1
        and (item.get("status") or {}).get("readyReplicas", 0) == item.get("spec", {}).get("replicas", 0)
        for item in production.values()
    )
    workload_checks = dataset_checks(manifest or {})
    service_account = snapshot.get("service_account") or {}
    service_account_identity = (
        (service_account.get("metadata") or {}).get("annotations") or {}
    ).get("azure.workload.identity/client-id")
    expected_identity = workload_identity_client_id or ""
    # One System pool can contain multiple nodes; do not assume one-node capacity.
    system_pool = len(system) == 1 and isinstance(system[0].get("count"), int) and system[0]["count"] >= 1

    checks = {
        "manifest_payload_integrity": manifest_hash_valid(manifest),
        "distributed_worker_count": isinstance(worker_count, int) and not isinstance(worker_count, bool) and worker_count >= 2,
        "azure_cli": snapshot.get("azure_cli") is True,
        "exact_subscription": (snapshot.get("account") or {}).get("id") == expected_subscription,
        "target_cluster_running": (cluster.get("powerState") or {}).get("code") == "Running",
        "system_pool_present": system_pool and bool(system[0].get("vmSize")),
        "benchmark_worker_pool_matches_topology": len(workers) == 1 and workers[0].get("count") == worker_count
            and bool(workers[0].get("vmSize"))
            and (workers[0].get("nodeLabels") or {}).get("workload") == "kaveon-benchmark-worker"
            and "kaveon.io/benchmark=true:NoSchedule" in (workers[0].get("nodeTaints") or []),
        "benchmark_coordinator_pool_present": len(coordinators) == 1 and coordinators[0].get("count", 0) >= 1
            and bool(coordinators[0].get("vmSize"))
            and "kaveon.io/benchmark=true:NoSchedule" in (coordinators[0].get("nodeTaints") or []),
        "same_benchmark_node_sku": bool(workers and coordinators)
            and workers[0].get("vmSize") == coordinators[0].get("vmSize"),

        "all_statefulsets_present": found,
        "production_engine_healthy_and_separate": production_ready and all(
            names[key] not in {"kaveon-coordinator", "kaveon-worker"} for key in ("kc", "kw")),
        "secrets_manifest_and_identity_present": snapshot.get("dependencies_present") is True,
        "workload_identity_client_id_matches": bool(expected_identity)
            and isinstance(service_account_identity, str)
            and service_account_identity.strip().lower() == expected_identity.strip().lower(),
        "benchmark_engine_live_trino_parked": found and objects[names["kc"]]["spec"].get("replicas") == 1
            and objects[names["kw"]]["spec"].get("replicas") == worker_count
            and objects[names["tc"]]["spec"].get("replicas") == 0 and objects[names["tw"]]["spec"].get("replicas") == 0,
        "role_resources_matched": found and pod_resources(objects[names["kc"]]) == pod_resources(objects[names["tc"]])
            and pod_resources(objects[names["kw"]]) == pod_resources(objects[names["tw"]]),
        "immutable_expected_kaveon_image": found and all(
            objects[names[key]]["spec"]["template"]["spec"]["containers"][0]["image"].endswith("@" + expected_kaveon_digest)
            for key in ("kc", "kw")),
        "immutable_trino_image": found and "@sha256:" in objects[names["tc"]]["spec"]["template"]["spec"]["containers"][0]["image"]
            and objects[names["tc"]]["spec"]["template"]["spec"]["containers"][0]["image"]
            == objects[names["tw"]]["spec"]["template"]["spec"]["containers"][0]["image"],
    }
    checks.update(workload_checks)
    topology = {
        "system_pool": [{"name": pool.get("name"), "count": pool.get("count"), "vm_size": pool.get("vmSize")}
                        for pool in system],
        "worker_pool": [{"name": pool.get("name"), "count": pool.get("count"), "vm_size": pool.get("vmSize"),
                         "labels": pool.get("nodeLabels"), "taints": pool.get("nodeTaints")}
                        for pool in workers],
        "coordinator_pool": [{"name": pool.get("name"), "count": pool.get("count"), "vm_size": pool.get("vmSize"),
                              "labels": pool.get("nodeLabels"), "taints": pool.get("nodeTaints")}
                             for pool in coordinators],
    }
    return {"checks": checks, "topology": topology, "ready": all(checks.values()),
            "blocked_by": [name for name, passed in checks.items() if not passed]}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--subscription", required=True)
    parser.add_argument("--resource-group", required=True)
    parser.add_argument("--cluster", required=True)
    parser.add_argument("--namespace", default="kaveon")
    parser.add_argument("--release", default="kaveon-benchmark", help="Trino Helm release name")
    parser.add_argument("--engine-release", default="kaveon-benchmark-engine", help="Isolated Kaveon Engine Helm release name")
    parser.add_argument("--manifest", type=Path, required=True)
    parser.add_argument("--kaveon-image-digest", required=True)
    parser.add_argument("--workload-identity-client-id", required=True,
                        help="Expected client ID annotated on the benchmark namespace's kaveon-engine service account.")
    parser.add_argument("--worker-count", type=int, default=2,
                        help="Declared worker nodes for the matched comparison (default: 2).")
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    azure = "az.cmd" if os.name == "nt" else "az"
    snapshot = {"azure_cli": shutil.which(azure) is not None}
    diagnostics = {}
    if snapshot["azure_cli"]:
        account = run([azure, "account", "show", "-o", "json"])
        cluster = run([azure, "aks", "show", "--subscription", args.subscription, "--resource-group", args.resource_group,
                       "--name", args.cluster, "-o", "json"])
        command = run([azure, "aks", "command", "invoke", "--subscription", args.subscription,
                       "--resource-group", args.resource_group, "--name", args.cluster,
                       "--command", f"kubectl -n {args.namespace} get statefulsets -o json", "-o", "json"], timeout=180)
        dependencies = run([azure, "aks", "command", "invoke", "--subscription", args.subscription,
            "--resource-group", args.resource_group, "--name", args.cluster,
            "--command", (f"kubectl -n {args.namespace} get secret/{args.engine_release}-engine-auth secret/{args.engine_release}-engine-tls "
                "secret/kaveon-engine-auth secret/kaveon-engine-tls "
                "secret/kaveon-trino-benchmark-auth secret/kaveon-trino-benchmark-tls "
                "configmap/kaveon-trino-benchmark-manifest serviceaccount/kaveon-engine -o name"), "-o", "json"], timeout=180)
        identity = run([azure, "aks", "command", "invoke", "--subscription", args.subscription,
            "--resource-group", args.resource_group, "--name", args.cluster,
            "--command", f"kubectl -n {args.namespace} get serviceaccount kaveon-engine -o json", "-o", "json"], timeout=180)
        diagnostics = {"account": account, "cluster": cluster, "statefulsets": command,
                       "dependencies": dependencies, "workload_identity_service_account": identity}
        try:
            snapshot["account"] = json.loads(account["stdout"])
            snapshot["cluster"] = json.loads(cluster["stdout"])
            envelope = json.loads(command["stdout"])
            if envelope.get("exitCode") != 0:
                raise ValueError(envelope.get("logs") or "AKS command failed")
            snapshot["statefulsets"] = parse_json(envelope.get("logs") or "")
            dependency_envelope = json.loads(dependencies["stdout"])
            snapshot["dependencies_present"] = dependency_envelope.get("exitCode") == 0
            identity_envelope = json.loads(identity["stdout"])
            if identity_envelope.get("exitCode") != 0:
                raise ValueError(identity_envelope.get("logs") or "AKS service account query failed")
            snapshot["service_account"] = parse_json(identity_envelope.get("logs") or "")
        except (json.JSONDecodeError, ValueError) as error:
            diagnostics["parse_error"] = f"{type(error).__name__}: {error}"
    manifest = json.loads(args.manifest.read_text(encoding="utf-8"))
    if args.worker_count < 2:
        parser.error("--worker-count must be at least 2 for distributed qualification")
    result = evaluate(snapshot, manifest, args.subscription, args.kaveon_image_digest, args.release,
                      worker_count=args.worker_count, engine_release=args.engine_release,
                      workload_identity_client_id=args.workload_identity_client_id)
    bounded_diagnostics = {}
    for name, diagnostic in diagnostics.items():
        if isinstance(diagnostic, dict):
            bounded_diagnostics[name] = {**diagnostic, "stdout": diagnostic.get("stdout", "")[-8000:],
                                         "stderr": diagnostic.get("stderr", "")[-8000:]}
        else:
            bounded_diagnostics[name] = diagnostic
    report = {"schema_version": 1, "checked_at": datetime.now(timezone.utc).isoformat(),
              "benchmark": "resource-matched distributed Kaveon versus Trino on AKS",
              **result, "diagnostics": bounded_diagnostics, "claim_evidence": False,
              "limitation": "Readiness only. This report is never performance or correctness evidence."}
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print(f"ready={str(report['ready']).lower()}; blocked_by={','.join(report['blocked_by']) or 'none'}")
    return 0 if report["ready"] else 2


if __name__ == "__main__":
    raise SystemExit(main())
