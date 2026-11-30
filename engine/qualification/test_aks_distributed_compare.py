import unittest
import unittest.mock
import sys
import tempfile
import json
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
from aks_distributed_compare import (active_worker_nodes, merge_stage_execution,
                                     summarize_successful_latencies, validate_topology,
                                     write_progress_checkpoint)


class ProgressCheckpointTests(unittest.TestCase):
    def test_writes_bounded_atomic_sidecar(self):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "report.json"
            progress = write_progress_checkpoint(
                output,
                started_at="2026-10-13T00:00:00+00:00",
                engine="kaveon",
                round_index=2,
                completed_rounds=3,
                cases_completed=12,
                throughput_rounds={"kaveon": 2, "trino": 1},
            )
            self.assertEqual(progress, output.with_name("report.json.progress.json"))
            payload = json.loads(progress.read_text())
            self.assertEqual(payload["state"], "running")
            self.assertEqual(payload["completed_rounds"], 3)
            self.assertEqual(payload["throughput_rounds"]["trino"], 1)
            self.assertFalse(progress.with_name(progress.name + ".tmp").exists())


class ExecutionSummaryTests(unittest.TestCase):
    def test_aggregates_additive_counters_and_stage_peaks(self):
        target = {}
        stages = [{"stage_id": 2, "tasks": [
            {"scan": {"object_metadata_cache_hits": 3},
                           "execution": {"compute_cpu_us": 7, "exchange_input_bytes": 100,
                           "exchange_hash_us": 2, "exchange_copy_allocations": 3,
                           "exchange_copied_bytes": 400, "compute_wall_us": 12,
                           "exchange_decode_bytes": 150, "memory_peak_bytes": 80,
                           "spill_peak_bytes": 20, "spill_bytes_written": 40,
                           "spill_runs_written": 2, "spill_compactions": 1,
                           "spill_compaction_input_bytes": 30,
                           "memory_reservation_calls": 5, "memory_reservation_bytes": 500,
                           "aggregate_input_rows": 80, "aggregate_groups_created": 8,
                           "aggregate_distinct_values_admitted": 4}},
            {"execution": {"compute_cpu_us": 11, "exchange_input_bytes": 200,
                           "exchange_decode_bytes": 250, "memory_peak_bytes": 60,
                           "spill_peak_bytes": 50, "spill_bytes_written": 70,
                           "spill_runs_written": 3, "spill_compactions": 2,
                           "spill_compaction_input_bytes": 90,
                           "memory_reservation_calls": 7, "memory_reservation_bytes": 700,
                           "aggregate_input_rows": 120, "aggregate_groups_created": 12,
                           "aggregate_distinct_values_admitted": 6}},
        ]}]
        merge_stage_execution(target, stages)
        merge_stage_execution(target, stages)
        summary = target["2"]
        self.assertEqual(summary["samples"], 2)
        self.assertEqual(summary["tasks_observed"], 4)
        self.assertEqual(summary["tasks_with_metrics"], 4)
        self.assertEqual(summary["tasks_with_cpu"], 4)
        self.assertEqual(summary["compute_cpu_us"], 36)
        self.assertEqual(summary["exchange_hash_us"], 4)
        self.assertEqual(summary["exchange_copy_allocations"], 6)
        self.assertEqual(summary["exchange_copied_bytes"], 800)
        self.assertEqual(summary["compute_wall_us"], 24)
        self.assertEqual(summary["exchange_input_bytes"], 600)
        self.assertEqual(summary["spill_bytes_written"], 220)
        self.assertEqual(summary["spill_compactions"], 6)
        self.assertEqual(summary["memory_peak_bytes"], 80)
        self.assertEqual(summary["spill_peak_bytes"], 50)
        self.assertEqual(summary["object_metadata_cache_hits"], 6)
        self.assertEqual(summary["memory_reservation_calls"], 24)
        self.assertEqual(summary["memory_reservation_bytes"], 2400)
        self.assertEqual(summary["aggregate_input_rows"], 400)
        self.assertEqual(summary["aggregate_groups_created"], 40)
        self.assertEqual(summary["aggregate_distinct_values_admitted"], 20)

    def test_missing_metrics_remain_visible_as_coverage_gap(self):
        summary = merge_stage_execution({}, [{"stage_id": 4, "tasks": [{}, {"execution": None}]}])["4"]
        self.assertEqual(summary["tasks_observed"], 2)
        self.assertEqual(summary["tasks_with_metrics"], 0)
        self.assertEqual(summary["tasks_with_cpu"], 0)
        self.assertEqual(summary["object_metadata_cache_hits"], 0)


class LatencySummaryTests(unittest.TestCase):
    def test_retains_successful_samples_counts_statistics_and_declared_order(self):
        results = [
            {"name": "join", "passed": True, "ms": 9.0},
            {"name": "count", "passed": True, "ms": 2.0},
            {"name": "join", "passed": False, "ms": 11.0},
            {"name": "count", "passed": True, "ms": 4.0},
        ]
        summary = summarize_successful_latencies(results, ["count", "join"])

        self.assertEqual([item["name"] for item in summary], ["count", "join"])
        self.assertEqual(summary[0]["successful_ms"], [2.0, 4.0])
        self.assertEqual(summary[0]["executions"], 2)
        self.assertEqual(summary[0]["successful"], 2)
        self.assertEqual(summary[0]["failed"], 0)
        self.assertEqual(summary[0]["statistics"]["median_ms"], 3.0)
        self.assertEqual(summary[0]["statistics"]["p50_ms"], 3.0)
        self.assertEqual(summary[0]["statistics"]["p95_ms"], 4.0)
        self.assertEqual(summary[0]["statistics"]["p99_ms"], 4.0)
        self.assertEqual(summary[1]["successful_ms"], [9.0])
        self.assertEqual(summary[1]["failed"], 1)

    def test_rejects_undeclared_result_names(self):
        with self.assertRaisesRegex(ValueError, "outside the declared workload"):
            summarize_successful_latencies(
                [{"name": "unexpected", "passed": True, "ms": 1.0}],
                ["count"],
            )


class TrinoAuthenticatorWaitTests(unittest.TestCase):
    """Trino answers HTTP before its password authenticators load; the runner
    waits through that gap and gives up on anything else."""

    def _engines(self, responses):
        from aks_distributed_compare import Engines
        engines = Engines.__new__(Engines)
        engines.calls = []

        def trino_query(sql):
            engines.calls.append(sql)
            outcome = responses.pop(0)
            if isinstance(outcome, Exception):
                raise outcome
            return outcome

        engines.trino_query = trino_query
        return engines

    def test_waits_through_the_startup_gap(self):
        gap = RuntimeError("POST https://trino/v1/statement returned HTTP 500: java.lang.IllegalStateException: authenticators were not loaded")
        engines = self._engines([gap, gap, [[1]]])
        import aks_distributed_compare
        with unittest.mock.patch.object(aks_distributed_compare.time, "sleep", lambda s: None):
            engines.wait_trino_authenticators(timeout=60)
        self.assertEqual(engines.calls, ["SELECT 1"] * 3)

    def test_any_other_failure_is_not_retried(self):
        engines = self._engines([RuntimeError("POST https://trino/v1/statement returned HTTP 401: Unauthorized")])
        with self.assertRaises(RuntimeError):
            engines.wait_trino_authenticators(timeout=60)
        self.assertEqual(len(engines.calls), 1)


def _pod(name, node, owner_kind, owner_name, *, ready=False, image_id=None):
    status = {"phase": "Running", "conditions":
              ([{"type": "Ready", "status": "True"}] if ready else [])}
    if image_id:
        status["containerStatuses"] = [{"imageID": image_id}]
    return {"metadata": {"namespace": "bench", "name": name, "uid": name + "-uid",
                          "ownerReferences": [{"kind": owner_kind, "name": owner_name, "controller": True}]},
            "spec": {"nodeName": node}, "status": status}


class FakeKube:
    namespace = "bench"

    def __init__(self, pods):
        self._pods = pods

    def pods(self):
        return self._pods


class CoTenantFilteringTests(unittest.TestCase):
    def test_both_engine_statefulsets_are_excluded_from_baseline(self):
        image = "docker-pullable://engine@sha256:" + "a" * 64
        kube = FakeKube([
            _pod("kaveon-worker-0", "node-a", "StatefulSet", "kaveon-worker", ready=True, image_id=image),
            _pod("kaveon-worker-1", "node-b", "StatefulSet", "kaveon-worker", ready=True, image_id=image),
            _pod("trino-worker-0", "node-a", "StatefulSet", "trino-worker"),
            _pod("metrics", "node-a", "Deployment", "metrics"),
            _pod("archive-ephemeral", "node-a", "Job", "catalog-archive"),
            _pod("api-rollout", "node-a", "ReplicaSet", "kaveon-api-abc", ready=False),
        ])
        runtime = active_worker_nodes(kube, "kaveon-worker", 2,
                                      ("kaveon-worker", "trino-worker"))
        self.assertEqual(runtime["co_tenants"], ["bench/Deployment/metrics"])
        self.assertEqual(runtime["co_tenant_placements"], ["node-a/bench/Deployment/metrics"])

    def test_controller_identity_ignores_pod_restart_suffix(self):
        image = "docker-pullable://engine@sha256:" + "a" * 64
        pods = [
            _pod("kaveon-worker-0", "node-a", "StatefulSet", "kaveon-worker", ready=True, image_id=image),
            _pod("kaveon-worker-1", "node-b", "StatefulSet", "kaveon-worker", ready=True, image_id=image),
            _pod("api-abc-123", "node-a", "ReplicaSet", "api-abc", ready=True),
        ]
        pods[-1]["metadata"]["namespace"] = "platform"
        runtime = active_worker_nodes(FakeKube(pods), "kaveon-worker", 2,
                                      ("kaveon-worker", "trino-worker"))
        self.assertEqual(runtime["co_tenants"], ["platform/ReplicaSet/api-abc"])

    def test_controller_identity_survives_worker_rescheduling(self):
        image = "docker-pullable://engine@sha256:" + "a" * 64
        pods = [
            _pod("kaveon-worker-0", "node-c", "StatefulSet", "kaveon-worker", ready=True, image_id=image),
            _pod("kaveon-worker-1", "node-d", "StatefulSet", "kaveon-worker", ready=True, image_id=image),
            _pod("metrics", "node-c", "Deployment", "metrics"),
        ]
        runtime = active_worker_nodes(FakeKube(pods), "kaveon-worker", 2,
                                      ("kaveon-worker", "trino-worker"))
        self.assertEqual(runtime["co_tenants"], ["bench/Deployment/metrics"])
        self.assertEqual(runtime["co_tenant_placements"], ["node-c/bench/Deployment/metrics"])

    def test_aks_command_pods_are_not_co_tenants(self):
        image = "docker-pullable://engine@sha256:" + "a" * 64
        pods = [
            _pod("kaveon-worker-0", "node-a", "StatefulSet", "kaveon-worker", ready=True, image_id=image),
            _pod("kaveon-worker-1", "node-b", "StatefulSet", "kaveon-worker", ready=True, image_id=image),
            {
                "metadata": {"namespace": "aks-command", "name": "command-random", "uid": "command-uid",
                              "ownerReferences": []},
                "spec": {"nodeName": "node-a"},
                "status": {"phase": "Running"},
            },
        ]
        runtime = active_worker_nodes(FakeKube(pods), "kaveon-worker", 2,
                                      ("kaveon-worker", "trino-worker"))
        self.assertEqual(runtime["co_tenants"], [])


class TopologyValidationTests(unittest.TestCase):
    def test_two_system_nodes_and_three_workers_are_accepted_and_recorded(self):
        class TopologyKube:
            def __init__(self):
                coord = {"requests": {"cpu": "500m", "memory": "1Gi"}}
                worker = {"requests": {"cpu": "1", "memory": "2Gi"}}
                kaveon = "acr/engine@sha256:" + "a" * 64
                trino = "trinodb/trino@sha256:" + "b" * 64
                self.objects = {
                    "kc": self._sts(1, kaveon, coord),
                    "kw": self._sts(3, kaveon, worker),
                    "tc": self._sts(0, trino, coord),
                    "tw": self._sts(0, trino, worker),
                }
                self._objects_by_name = dict(zip(
                    ("kaveon-coordinator", "kaveon-worker", "trino-coordinator", "trino-worker"),
                    self.objects.values(),
                ))
                self._nodes = [
                    self._node("system-0", "system"), self._node("system-1", "system"),
                    self._node("worker-0", "workers", workload="kaveon-worker"),
                    self._node("worker-1", "workers", workload="kaveon-worker"),
                    self._node("worker-2", "workers", workload="kaveon-worker"),
                ]

            @staticmethod
            def _sts(replicas, image, resources):
                return {"spec": {"replicas": replicas, "template": {"spec": {"containers": [
                    {"image": image, "resources": resources}]}}}}

            @staticmethod
            def _node(name, pool, workload=None):
                labels = {"kubernetes.azure.com/agentpool": pool,
                          "node.kubernetes.io/instance-type": "Standard_D4s_v3"}
                if workload:
                    labels["workload"] = workload
                return {"metadata": {"name": name, "labels": labels},
                        "status": {"conditions": [{"type": "Ready", "status": "True"}],
                                   "nodeInfo": {"osImage": "linux", "kernelVersion": "k",
                                                  "containerRuntimeVersion": "containerd", "kubeletVersion": "v1"}}}

            def statefulset(self, name):
                return self._objects_by_name[name]

            def nodes(self):
                return self._nodes

        result = validate_topology(
            TopologyKube(),
            {"kaveon_coordinator": "kaveon-coordinator", "kaveon_worker": "kaveon-worker",
             "trino_coordinator": "trino-coordinator", "trino_worker": "trino-worker"},
            3, "sha256:" + "a" * 64,
        )
        self.assertTrue(result["checks"]["system_pool_ready_worker_nodes_matched"])
        self.assertEqual(result["system_node_count"], 2)
        self.assertEqual(result["worker_node_count"], 3)

    def test_unready_system_or_worker_nodes_fail_preflight(self):
        class Kube:
            def __init__(self):
                self.statefulsets = {
                    "kaveon-coordinator": TopologyValidationTests._sts(1, "acr/engine@sha256:" + "a" * 64, "coord"),
                    "kaveon-worker": TopologyValidationTests._sts(3, "acr/engine@sha256:" + "a" * 64, "worker"),
                    "trino-coordinator": TopologyValidationTests._sts(0, "trino@sha256:" + "b" * 64, "coord"),
                    "trino-worker": TopologyValidationTests._sts(0, "trino@sha256:" + "b" * 64, "worker"),
                }
                self._nodes = [
                    TopologyValidationTests._node("system-0", "system", ready=False),
                    TopologyValidationTests._node("worker-0", "workers", workload="kaveon-worker"),
                    TopologyValidationTests._node("worker-1", "workers", workload="kaveon-worker"),
                    TopologyValidationTests._node("worker-2", "workers", workload="kaveon-worker"),
                ]

            def statefulset(self, name):
                return self.statefulsets[name]

            def nodes(self):
                return self._nodes

        with self.assertRaisesRegex(RuntimeError, "system_pool_ready_worker_nodes_matched"):
            validate_topology(
                Kube(),
                {"kaveon_coordinator": "kaveon-coordinator", "kaveon_worker": "kaveon-worker",
                 "trino_coordinator": "trino-coordinator", "trino_worker": "trino-worker"},
                3, "sha256:" + "a" * 64,
            )

    @staticmethod
    def _sts(replicas, image, resources):
        return {"spec": {"replicas": replicas, "template": {"spec": {"containers": [
            {"image": image, "resources": resources}]}}}}

    @staticmethod
    def _node(name, pool, workload=None, ready=True):
        labels = {"kubernetes.azure.com/agentpool": pool,
                  "node.kubernetes.io/instance-type": "Standard_D4s_v3"}
        if workload:
            labels["workload"] = workload
        conditions = ([{"type": "Ready", "status": "True"}] if ready
                      else [{"type": "Ready", "status": "False"}])
        return {"metadata": {"name": name, "labels": labels},
                "status": {"conditions": conditions,
                           "nodeInfo": {"osImage": "linux", "kernelVersion": "k",
                                        "containerRuntimeVersion": "containerd", "kubeletVersion": "v1"}}}


if __name__ == "__main__":
    unittest.main()
