import hashlib
import json
import unittest

from benchmarks.sql.gates.aks_trino_benchmark_preflight import (evaluate, dataset_checks, manifest_hash_valid,
    SCALE_504M_POLICY, SCALE_504M_QUERY_IDS)
from engine.qualification.aks_distributed_compare import validate_topology
from engine.qualification.same_files import EXTENDED_QUERIES
from engine.qualification.manifest_integrity import manifest_payload_sha256


def sts(name, replicas, image, resources):
    role = "coordinator" if "coordinator" in name else "worker"
    workload = f"kaveon-benchmark-{role}" if name.startswith("kaveon-benchmark-") else None
    return {"metadata": {"name": name}, "spec": {"replicas": replicas, "template": {"spec": {
        **({"nodeSelector": {"workload": workload}} if workload else {}), "containers": [
        {"name": "engine", "image": image, "resources": resources}]}}},
        "status": {"readyReplicas": replicas}}


class PreflightTests(unittest.TestCase):
    def test_504m_policy_has_repeated_activation_and_warm_measurements(self):
        self.assertEqual(SCALE_504M_POLICY["rounds"], 5)
        self.assertEqual(SCALE_504M_POLICY["warmups"], 1)
        self.assertEqual(SCALE_504M_POLICY["repetitions_per_round"], 4)
        self.assertEqual(SCALE_504M_POLICY["throughput_repeats"], 1)
        self.assertEqual(SCALE_504M_POLICY["concurrency"], 4)
        self.assertEqual(
            SCALE_504M_POLICY["rounds"] * SCALE_504M_POLICY["repetitions_per_round"],
            20,
        )

    def scale_504m_manifest(self):
        manifest = {
            "workload": "existing-504m-delta",
            "benchmark_policy": dict(SCALE_504M_POLICY),
            "dataset": {
                "kind": "delta_504m", "rows": 504_000_000, "active_file_count": 2,
                "table": {"format": "Delta", "location": "usage/events"},
                "objects": [
                    {"path": "usage/events/part-0.parquet", "parquet_data": True,
                     "sha256": "a" * 64, "content_md5": "bWQ1", "bytes": 123},
                    {"path": "usage/events/part-1.parquet", "parquet_data": True,
                     "sha256": "c" * 64, "content_md5": "bWQ1", "bytes": 456},
                    {"path": "usage/events/_delta_log/000.json", "parquet_data": False,
                     "sha256": "d" * 64, "content_md5": "bWQ1", "bytes": 12},
                ],
            },
            "query_corpus": {"sha256": "e" * 64, "queries": {
                name: {"sql": "SELECT 1", "result_rows": 1, "result_sha256": "f" * 64}
                for name in SCALE_504M_QUERY_IDS
            }},
        }
        manifest["manifest_payload_sha256"] = manifest_payload_sha256(manifest)
        return manifest

    def test_504m_existing_delta_manifest_is_accepted_by_dataset_preflight(self):
        checks = dataset_checks(self.scale_504m_manifest())
        self.assertEqual(checks, {
            "scale_504m_exact_snapshot": True,
            "scale_504m_exact_corpus": True,
            "scale_504m_fixed_policy": True,
        })

    def test_504m_preflight_rejects_wrong_row_count_and_missing_query(self):
        manifest = self.scale_504m_manifest()
        manifest["dataset"]["rows"] -= 1
        del manifest["query_corpus"]["queries"]["Y02"]
        checks = dataset_checks(manifest)
        self.assertFalse(manifest_hash_valid(manifest))
        self.assertFalse(checks["scale_504m_exact_snapshot"])
        self.assertFalse(checks["scale_504m_exact_corpus"])
        self.assertTrue(checks["scale_504m_fixed_policy"])

    def test_504m_preflight_rejects_policy_drift(self):
        manifest = self.scale_504m_manifest()
        manifest["benchmark_policy"]["warmups"] = 0
        self.assertFalse(dataset_checks(manifest)["scale_504m_fixed_policy"])
        self.assertFalse(manifest_hash_valid(manifest))

    def snapshot(self, worker_count, *, system_count=1, system_sku="D4", worker_sku="D4"):
        digest = "sha256:" + "a" * 64
        kimage, timage = "acr/engine@" + digest, "trinodb/trino@sha256:" + "b" * 64
        coord = {"requests": {"cpu": "500m", "memory": "1Gi"}, "limits": {"cpu": "2", "memory": "4Gi"}}
        worker = {"requests": {"cpu": "1", "memory": "2Gi"}, "limits": {"cpu": "3", "memory": "6Gi"}}
        snapshot = {"azure_cli": True, "dependencies_present": True, "account": {"id": "sub"},
            "service_account": {"metadata": {"annotations": {
                "azure.workload.identity/client-id": "identity-client-id"}}},
            "cluster": {"powerState": {"code": "Running"},
            "agentPoolProfiles": [{"mode": "System", "name": "system", "count": system_count, "vmSize": system_sku},
                {"mode": "User", "name": "benchmark-workers", "count": worker_count, "vmSize": worker_sku, "nodeLabels": {"workload": "kaveon-benchmark-worker"}, "nodeTaints": ["kaveon.io/benchmark=true:NoSchedule"]},
                {"mode": "User", "name": "benchmark-coordinator", "count": 1, "vmSize": worker_sku, "nodeLabels": {"workload": "kaveon-benchmark-coordinator"}, "nodeTaints": ["kaveon.io/benchmark=true:NoSchedule"]}]},
            "statefulsets": {"items": [sts("kaveon-coordinator", 1, kimage, coord), sts("kaveon-worker", worker_count, kimage, worker),
                sts("kaveon-benchmark-engine-coordinator", 1, kimage, coord), sts("kaveon-benchmark-engine-worker", worker_count, kimage, worker),
                sts("kaveon-benchmark-trino-coordinator", 0, timage, coord), sts("kaveon-benchmark-trino-worker", 0, timage, worker)]}}
        objects = [{"path": name, "sha256": "c" * 64, "content_md5": "bWQ1", "bytes": 1, "parquet_data": name.endswith("parquet")}
                   for name in ("events/data.parquet", "events/log", "customers/data.parquet", "customers/log")]
        manifest = {"dataset": {"rows": 5_000_000, "customers": 100_000, "objects": objects},
            "query_corpus": {"sha256": hashlib.sha256(json.dumps(EXTENDED_QUERIES, sort_keys=True, separators=(",", ":")).encode()).hexdigest(),
                             "queries": {name: {} for name in EXTENDED_QUERIES}}}
        manifest["manifest_payload_sha256"] = manifest_payload_sha256(manifest)
        return snapshot, manifest, digest

    def test_matched_parked_three_worker_deployment_is_ready(self):
        snapshot, manifest, digest = self.snapshot(3)
        self.assertTrue(evaluate(snapshot, manifest, "sub", digest, "kaveon-benchmark",
            worker_count=3, workload_identity_client_id="identity-client-id")["ready"])

    def test_matched_two_worker_work_cluster_with_separate_system_sku_is_ready(self):
        snapshot, manifest, digest = self.snapshot(
            2, system_count=2, system_sku="Standard_D4s_v5", worker_sku="Standard_B2s")
        result = evaluate(snapshot, manifest, "sub", digest, "kaveon-benchmark",
            worker_count=2, workload_identity_client_id="identity-client-id")
        self.assertTrue(result["ready"], result["blocked_by"])
        self.assertTrue(result["checks"]["same_benchmark_node_sku"])

    def test_single_worker_is_not_accepted_as_distributed_qualification(self):
        snapshot, manifest, digest = self.snapshot(1)
        result = evaluate(snapshot, manifest, "sub", digest, "kaveon-benchmark",
            worker_count=1, workload_identity_client_id="identity-client-id")
        self.assertFalse(result["ready"])
        self.assertIn("distributed_worker_count", result["blocked_by"])

    def test_benchmark_preflight_rejects_a_wrong_workload_identity_client_id(self):
        snapshot, manifest, digest = self.snapshot(2)
        result = evaluate(snapshot, manifest, "sub", digest, "kaveon-benchmark",
            worker_count=2, workload_identity_client_id="different-client-id")
        self.assertFalse(result["ready"])
        self.assertIn("workload_identity_client_id_matches", result["blocked_by"])

    def test_benchmark_preflight_rejects_an_unannotated_service_account(self):
        snapshot, manifest, digest = self.snapshot(2)
        snapshot["service_account"]["metadata"]["annotations"].pop(
            "azure.workload.identity/client-id")
        result = evaluate(snapshot, manifest, "sub", digest, "kaveon-benchmark",
            worker_count=2, workload_identity_client_id="identity-client-id")
        self.assertFalse(result["ready"])
        self.assertIn("workload_identity_client_id_matches", result["blocked_by"])

    def test_two_worker_runtime_topology_keeps_role_resources_matched(self):
        digest = "sha256:" + "a" * 64
        coord = {"requests": {"cpu": "500m", "memory": "1Gi"}, "limits": {"cpu": "2", "memory": "4Gi"}}
        worker = {"requests": {"cpu": "1", "memory": "2Gi"}, "limits": {"cpu": "3", "memory": "6Gi"}}

        def runtime_sts(replicas, image, resources, selector):
            return {"spec": {"replicas": replicas, "template": {"spec": {"nodeSelector": selector, "containers": [
                {"image": image, "resources": resources}]}}}}

        class FakeKube:
            def statefulset(self, name):
                return {
                    "kaveon-benchmark-engine-coordinator": runtime_sts(1, "acr/engine@" + digest, coord, {"workload": "kaveon-benchmark-coordinator"}),
                    "kaveon-benchmark-engine-worker": runtime_sts(2, "acr/engine@" + digest, worker, {"workload": "kaveon-benchmark-worker"}),
                    "kaveon-benchmark-trino-coordinator": runtime_sts(0, "acr/trino@sha256:" + "b" * 64, coord, {"workload": "kaveon-benchmark-coordinator"}),
                    "kaveon-benchmark-trino-worker": runtime_sts(0, "acr/trino@sha256:" + "b" * 64, worker, {"workload": "kaveon-benchmark-worker"}),
                }[name]

            def nodes(self):
                return [
                    {"metadata": {"name": f"system-{index}", "labels": {
                        "kubernetes.azure.com/agentpool": "system", "node.kubernetes.io/instance-type": "Standard_D4s_v5"}},
                     "status": {"conditions": [{"type": "Ready", "status": "True"}]}}
                    for index in range(2)
                ] + [
                    {"metadata": {"name": "benchmark-coordinator-0", "labels": {
                        "workload": "kaveon-benchmark-coordinator", "node.kubernetes.io/instance-type": "Standard_D4s_v5"}},
                     "status": {"conditions": [{"type": "Ready", "status": "True"}]}}
                ] + [
                    {"metadata": {"name": f"worker-{index}", "labels": {
                        "workload": "kaveon-benchmark-worker", "node.kubernetes.io/instance-type": "Standard_B2s"}},
                     "status": {"conditions": [{"type": "Ready", "status": "True"}]}}
                    for index in range(2)
                ]

        names = {"kaveon_coordinator": "kaveon-benchmark-engine-coordinator", "kaveon_worker": "kaveon-benchmark-engine-worker",
                 "trino_coordinator": "kaveon-benchmark-trino-coordinator", "trino_worker": "kaveon-benchmark-trino-worker"}
        result = validate_topology(FakeKube(), names, 2, digest)
        self.assertEqual(result["worker_node_skus"], ["Standard_B2s"])
        self.assertEqual(result["system_node_skus"], ["Standard_D4s_v5"])
        self.assertEqual(result["coordinator_node_skus"], ["Standard_D4s_v5"])
        self.assertTrue(result["checks"]["worker_resources_matched"])


if __name__ == "__main__":
    unittest.main()
