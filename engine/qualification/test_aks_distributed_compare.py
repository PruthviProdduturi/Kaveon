import unittest
import unittest.mock
import sys
import tempfile
import json
import hashlib
import subprocess
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
from aks_distributed_compare import (active_worker_nodes, merge_stage_execution,
                                     summarize_successful_latencies, write_progress_checkpoint,
                                     summarize_numeric_metrics, summarize_stage_execution,
                                     write_report_checkpoint, write_sample_checkpoint, Engines,
                                     query_admission_wait_ms, validate_isolated_targets,
                                     run_aks_trino_client_contract,
                                     production_state, active_query_ids,
                                     validate_trino_client_contract_report,
                                     workload_identity_token,
                                     verify_blobs, evaluate_performance_target,
                                     summarize_case_resources,
                                     apply_runtime_qualification_gates,
                                     ProductionLoadGuard, validate_topology)
from aks_504m_policy import SCALE_504M_POLICY, SCALE_504M_QUERY_IDS


def exact_observations(fixture_cases):
    observations = {}
    for case in fixture_cases:
        expected_error = case.get("expected_error")
        observation = ({"error": expected_error} if expected_error is not None
                       else {"columns": [], "rows": []})
        observations[case["name"]] = {
            "sql": case["sql"],
            "reference": observation,
            "kaveon": json.loads(json.dumps(observation)),
            "exact": True,
        }
    return observations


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
                phase="trino throughput round 2",
            )
            self.assertEqual(progress, output.with_name("report.json.progress.json"))
            payload = json.loads(progress.read_text())
            self.assertEqual(payload["state"], "running")
            self.assertEqual(payload["completed_rounds"], 3)
            self.assertEqual(payload["throughput_rounds"]["trino"], 1)
            self.assertEqual(payload["phase"], "trino throughput round 2")
            self.assertFalse(progress.with_name(progress.name + ".tmp").exists())

    def test_report_checkpoint_atomically_preserves_completed_samples(self):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "report.json"
            report = {"cases": {"high_groups": {"kaveon_ms": [120.0]}},
                      "throughput": {"kaveon": [{"successful_qps": 3.0}]}}
            written = write_report_checkpoint(
                output, report, phase="kaveon throughput round 1", completed_rounds=2
            )
            self.assertEqual(written, output)
            payload = json.loads(output.read_text())
            self.assertEqual(payload["checkpoint"]["completed_rounds"], 2)
            self.assertEqual(payload["cases"]["high_groups"]["kaveon_ms"], [120.0])
            self.assertEqual(payload["throughput"]["kaveon"][0]["successful_qps"], 3.0)
            self.assertFalse(output.with_name(output.name + ".checkpoint.tmp").exists())

    def test_sample_checkpoint_keeps_partial_engine_phase_recoverable(self):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "report.json"
            report = {"started_at": "2026-12-04T00:00:00+00:00",
                      "cases": {"sum": {"kaveon_ms": [123.0]}},
                      "throughput": {"kaveon": [], "trino": []}}
            write_sample_checkpoint(
                output,
                report,
                started_at=report["started_at"],
                engine="kaveon",
                round_index=1,
                completed_rounds=1,
                cases_completed=1,
                throughput_rounds={"kaveon": 0, "trino": 1},
                phase="kaveon latency sum sample 1 in round 1",
            )
            saved = json.loads(output.read_text())
            progress = json.loads(output.with_name("report.json.progress.json").read_text())
            self.assertEqual(saved["cases"]["sum"]["kaveon_ms"], [123.0])
            self.assertEqual(saved["checkpoint"]["phase"], "kaveon latency sum sample 1 in round 1")
            self.assertEqual(progress["current_engine"], "kaveon")
            self.assertEqual(progress["cases_completed"], 1)
            self.assertEqual(progress["phase"], "kaveon latency sum sample 1 in round 1")


class ProductionLoadGuardTests(unittest.TestCase):
    def test_checks_active_queries_without_history_cap_false_positive(self):
        guard = ProductionLoadGuard.__new__(ProductionLoadGuard)
        guard.url = "https://engine.example"
        guard.headers = {"Authorization": "Bearer test"}
        guard.context = object()
        with unittest.mock.patch(
            "aks_distributed_compare.http", return_value=(200, {}, [])
        ) as request:
            self.assertEqual(guard.assert_idle(), {"active_queries": 0})
        self.assertEqual(
            request.call_args.args[:3],
            ("GET", "https://engine.example/v1/query?active_only=true", guard.headers),
        )

    def test_fails_closed_when_active_query_is_returned(self):
        guard = ProductionLoadGuard.__new__(ProductionLoadGuard)
        guard.url = "https://engine.example"
        guard.headers = {"Authorization": "Bearer test"}
        guard.context = object()
        with unittest.mock.patch(
            "aks_distributed_compare.http",
            return_value=(200, {}, [{"id": "running-1", "state": "RUNNING"}]),
        ):
            with self.assertRaisesRegex(RuntimeError, "active queries"):
                guard.assert_idle()

    def test_fails_closed_when_active_query_view_hits_its_limit(self):
        guard = ProductionLoadGuard.__new__(ProductionLoadGuard)
        guard.url = "https://engine.example"
        guard.headers = {"Authorization": "Bearer test"}
        guard.context = object()
        records = [{"id": f"running-{index}", "state": "RUNNING"} for index in range(100)]
        with unittest.mock.patch(
            "aks_distributed_compare.http", return_value=(200, {}, records)
        ):
            with self.assertRaisesRegex(RuntimeError, "reached its limit"):
                guard.assert_idle()


class KaveonCatalogBootstrapTests(unittest.TestCase):
    def test_catalog_columns_use_persisted_shape_for_idempotent_bootstrap(self):
        engines = Engines.__new__(Engines)
        engines.catalog_id = "bench-test"
        engines.schema_id = "bench-schema-test"
        engines.catalog = "bench_test"
        engines.schema = "usage"
        engines.catalog_token = "test-catalog-token"
        engines.kaveon_url = "https://engine.example"
        engines.kaveon_ssl = object()
        engines.manifest = {
            "dataset": {
                "account": "lake",
                "container": "data",
                "prefix": "snapshots/test",
                "table": {
                    "name": "events",
                    "location": "public/events",
                    "format": "Delta",
                    "schema": "usage",
                    "columns": [
                        {"name": "user_id", "sql_type": "BIGINT", "data_type": "Int64", "nullable": True}
                    ],
                },
            }
        }
        calls = []

        def request(method, path, body=None, catalog=False):
            calls.append((method, path, body, catalog))
            if method == "POST" and path.endswith("/tables"):
                raise RuntimeError("POST returned HTTP 409")
            if method == "GET" and path.endswith("/tables/bench-test-events"):
                return {
                    "id": "bench-test-events",
                    "schema_id": "bench-schema-test",
                    "name": "events",
                    "revision": 2,
                    "location": "public/events",
                    "access": "Shortcut",
                    "format": "Delta",
                    "columns": [{"name": "user_id", "data_type": "Int64", "nullable": True}],
                    "lifecycle": "Active",
                }
            return {}

        engines.krequest = request
        with unittest.mock.patch.dict(
            "os.environ", {"KAVEON_WORKLOAD_IDENTITY_REFERENCE": "test-reader"}
        ), unittest.mock.patch("aks_distributed_compare.http", return_value=(200, {}, {})):
            engines.bootstrap_kaveon()
        table_post = next(call for call in calls if call[0] == "POST" and call[1].endswith("/tables"))
        self.assertEqual(
            table_post[2]["columns"],
            [{"name": "user_id", "data_type": "Int64", "nullable": True}],
        )

class TrinoClientContractJobTests(unittest.TestCase):
    def test_remote_contract_runs_with_secret_file_paths_and_restores_parked_trino(self):
        class Kube:
            def __init__(self):
                self.scales = []

            def statefulset(self, name):
                return {"spec": {"replicas": 0}}

            def scale(self, name, replicas):
                self.scales.append((name, replicas))

            def wait_ready(self, name, replicas):
                return {"spec": {"replicas": replicas}}

            def wait_pods_gone(self, name):
                return None

        kube = Kube()
        ordering = []
        with tempfile.TemporaryDirectory() as directory, unittest.mock.patch.dict(
            "os.environ", {
                "KAVEON_URL": "https://kaveon-benchmark.kaveon.svc.cluster.local:8080",
                "TRINO_URL": "https://kaveon-trino-benchmark-trino.kaveon.svc.cluster.local:8443",
                "KAVEON_EXPECTED_IMAGE_DIGEST": "sha256:" + "a" * 64,
            }, clear=False,
        ), unittest.mock.patch("aks_distributed_compare.subprocess.run") as run:
            output = Path(directory) / "comparison.json"
            fixture_path = Path(__file__).parent / "fixtures" / "trino-client-contract.json"
            fixture_bytes = fixture_path.read_bytes()
            fixture_cases = json.loads(fixture_bytes)

            def run_contract(command, **kwargs):
                ordering.append("client-contract")
                report_path = Path(command[command.index("--output") + 1])
                report_path.write_text(json.dumps({
                    "endpoint_scope": "remote-https",
                    "fixture_sha256": hashlib.sha256(fixture_bytes).hexdigest(),
                    "reference_version": "483",
                    "client_version": "0.339.0",
                    "kaveon_image_id": "sha256:" + "a" * 64,
                    "cases": exact_observations(fixture_cases),
                    "summary": {"passed": len(fixture_cases), "total": len(fixture_cases), "failed": 0},
                }))
                return type("Process", (), {"returncode": 0})()

            run.side_effect = run_contract
            report = run_aks_trino_client_contract(
                kube, "benchmark-trino-coordinator", "benchmark-trino-worker", output,
                worker_count=2, kaveon_catalog="bench_abc", kaveon_schema="usage",
                before_contract=lambda: ordering.append("catalog-bootstrap"),
            )

        self.assertEqual(report["summary"]["passed"], len(fixture_cases))
        self.assertEqual(report["deployment_environment"], "AKS")
        self.assertEqual(report["execution_attestation"], {
            "runner": "aks_distributed_compare",
            "endpoint_scope": "in-cluster-service-dns",
        })
        self.assertEqual(kube.scales, [
            ("benchmark-trino-coordinator", 1),
            ("benchmark-trino-worker", 2),
            ("benchmark-trino-worker", 0),
            ("benchmark-trino-coordinator", 0),
        ])
        self.assertEqual(ordering, ["catalog-bootstrap", "client-contract"])
        command = run.call_args.args[0]
        self.assertIn("--allow-remote-endpoints", command)
        self.assertIn("/auth/security.json", command)
        self.assertIn("/trino-auth/client-password", command)
        self.assertEqual(command[command.index("--kaveon-catalog") + 1], "bench_abc")
        self.assertEqual(command[command.index("--kaveon-schema") + 1], "usage")
        self.assertNotIn("bearer", " ".join(command).lower())

    def test_client_contract_failure_still_restores_parked_trino(self):
        class Kube:
            def __init__(self):
                self.scales = []

            def statefulset(self, name):
                return {"spec": {"replicas": 0}}

            def scale(self, name, replicas):
                self.scales.append((name, replicas))

            def wait_ready(self, name, replicas):
                return None

            def wait_pods_gone(self, name):
                return None

        kube = Kube()
        with tempfile.TemporaryDirectory() as directory, unittest.mock.patch.dict(
            "os.environ", {
                "KAVEON_URL": "https://kaveon-benchmark.kaveon.svc.cluster.local:8080",
                "TRINO_URL": "https://kaveon-trino-benchmark-trino.kaveon.svc.cluster.local:8443",
                "KAVEON_EXPECTED_IMAGE_DIGEST": "sha256:" + "a" * 64,
            }, clear=False,
        ), unittest.mock.patch("aks_distributed_compare.subprocess.run") as run:
            def run_contract(command, **kwargs):
                report_path = Path(command[command.index("--output") + 1])
                report_path.write_text(json.dumps({"summary": {"passed": 0, "total": 0, "failed": 0}}))
                return type("Process", (), {"returncode": 1})()

            run.side_effect = run_contract
            with self.assertRaisesRegex(RuntimeError, "process failed"):
                run_aks_trino_client_contract(
                    kube, "benchmark-trino-coordinator", "benchmark-trino-worker",
                    Path(directory) / "r.json",
                )
        self.assertEqual(kube.scales[-2:], [
            ("benchmark-trino-worker", 0), ("benchmark-trino-coordinator", 0),
        ])

    def test_contract_gate_rejects_empty_or_partial_corpus(self):
        fixture_path = Path(__file__).parent / "fixtures" / "trino-client-contract.json"
        fixture_bytes = fixture_path.read_bytes()
        fixture_cases = json.loads(fixture_bytes)
        digest = hashlib.sha256(fixture_bytes).hexdigest()
        expected_image = "sha256:" + "b" * 64

        def report_for(cases):
            return {
                "deployment_environment": "AKS",
                "execution_attestation": {
                    "runner": "aks_distributed_compare",
                    "endpoint_scope": "in-cluster-service-dns",
                },
                "fixture_sha256": digest,
                "reference_version": "483",
            "client_version": "0.339.0",
                "kaveon_image_id": expected_image,
                "cases": cases,
                "summary": {"passed": len(cases), "total": len(cases), "failed": 0},
            }

        with self.assertRaisesRegex(RuntimeError, "corpus mismatch"):
            validate_trino_client_contract_report(
                report_for({}), expected_image_digest=expected_image)
        partial = exact_observations(fixture_cases[:-1])
        with self.assertRaisesRegex(RuntimeError, "corpus mismatch"):
            validate_trino_client_contract_report(
                report_for(partial), expected_image_digest=expected_image)

    def test_contract_gate_rejects_changed_fixture_reference_image_and_failed_case(self):
        fixture_path = Path(__file__).parent / "fixtures" / "trino-client-contract.json"
        fixture_bytes = fixture_path.read_bytes()
        fixture_cases = json.loads(fixture_bytes)
        names = [case["name"] for case in fixture_cases]
        expected_image = "sha256:" + "c" * 64
        good_cases = exact_observations(fixture_cases)
        good_report = {
            "deployment_environment": "AKS",
            "execution_attestation": {
                "runner": "aks_distributed_compare",
                "endpoint_scope": "in-cluster-service-dns",
            },
            "fixture_sha256": hashlib.sha256(fixture_bytes).hexdigest(),
            "reference_version": "483",
            "client_version": "0.339.0",
            "kaveon_image_id": expected_image,
            "cases": good_cases,
            "summary": {"passed": len(names), "total": len(names), "failed": 0},
        }

        for field, bad_value in (("fixture_sha256", "wrong"),
                                 ("reference_version", "484"),
                                 ("client_version", "0.338.0"),
                                 ("kaveon_image_id", "sha256:" + "d" * 64)):
            bad_report = dict(good_report, **{field: bad_value})
            with self.subTest(field=field), self.assertRaises(RuntimeError):
                validate_trino_client_contract_report(
                    bad_report, expected_image_digest=expected_image)

        failed = dict(good_report)
        failed["cases"] = dict(good_cases, **{names[0]: {**good_cases[names[0]], "exact": False}})
        failed["summary"] = {"passed": len(names) - 1, "total": len(names), "failed": 1}
        with self.assertRaisesRegex(RuntimeError, "failed"):
            validate_trino_client_contract_report(
                failed, expected_image_digest=expected_image)

    def test_contract_gate_rejects_claimed_exact_without_matching_observations(self):
        fixture_path = Path(__file__).parent / "fixtures" / "trino-client-contract.json"
        fixture_bytes = fixture_path.read_bytes()
        fixture_cases = json.loads(fixture_bytes)
        expected_image = "sha256:" + "e" * 64
        cases = exact_observations(fixture_cases)
        good_report = {
            "deployment_environment": "AKS",
            "execution_attestation": {
                "runner": "aks_distributed_compare",
                "endpoint_scope": "in-cluster-service-dns",
            },
            "fixture_sha256": hashlib.sha256(fixture_bytes).hexdigest(),
            "reference_version": "483",
            "client_version": "0.339.0",
            "kaveon_image_id": expected_image,
            "cases": cases,
            "summary": {"passed": len(cases), "total": len(cases), "failed": 0},
        }

        for mutate in (
            lambda row: row.pop("reference"),
            lambda row: row.update(sql="SELECT 0"),
            lambda row: row["kaveon"].update(client_decode_error="decode failed"),
            lambda row: row["kaveon"].update(rows=[[1]]),
            lambda row: row["kaveon"].update(columns=[{"name": "wrong", "type": "integer"}]),
        ):
            bad_report = json.loads(json.dumps(good_report))
            mutate(bad_report["cases"][fixture_cases[0]["name"]])
            with self.subTest(mutate=mutate), self.assertRaisesRegex(RuntimeError, "failed"):
                validate_trino_client_contract_report(
                    bad_report, expected_image_digest=expected_image)

    def test_contract_gate_rejects_claimed_exact_with_incompatible_or_wrong_expected_error(self):
        fixture_path = Path(__file__).parent / "fixtures" / "trino-client-contract.json"
        fixture_bytes = fixture_path.read_bytes()
        fixture_cases = json.loads(fixture_bytes)
        cases = exact_observations(fixture_cases)
        expected_image = "sha256:" + "f" * 64
        report = {
            "deployment_environment": "AKS",
            "execution_attestation": {
                "runner": "aks_distributed_compare",
                "endpoint_scope": "in-cluster-service-dns",
            },
            "fixture_sha256": hashlib.sha256(fixture_bytes).hexdigest(),
            "reference_version": "483",
            "client_version": "0.339.0",
            "kaveon_image_id": expected_image,
            "cases": cases,
            "summary": {"passed": len(cases), "total": len(cases), "failed": 0},
        }
        error_case = next(case for case in fixture_cases if case.get("expected_error"))
        different_engine_error = json.loads(json.dumps(report))
        different_engine_error["cases"][error_case["name"]]["kaveon"]["error"]["code"] += 1
        with self.assertRaisesRegex(RuntimeError, "failed"):
            validate_trino_client_contract_report(
                different_engine_error, expected_image_digest=expected_image)

        wrong_reference_error = json.loads(json.dumps(report))
        wrong_reference_error["cases"][error_case["name"]]["reference"]["error"]["name"] = "OTHER_ERROR"
        wrong_reference_error["cases"][error_case["name"]]["kaveon"]["error"]["name"] = "OTHER_ERROR"
        with self.assertRaisesRegex(RuntimeError, "failed"):
            validate_trino_client_contract_report(
                wrong_reference_error, expected_image_digest=expected_image)

    def test_contract_gate_rejects_remote_endpoint_report_mislabeled_as_aks(self):
        fixture_path = Path(__file__).parent / "fixtures" / "trino-client-contract.json"
        fixture_bytes = fixture_path.read_bytes()
        cases = json.loads(fixture_bytes)
        image_digest = "sha256:" + "9" * 64
        report = {
            "deployment_environment": "remote-https",
            "endpoint_scope": "remote-https",
            "fixture_sha256": hashlib.sha256(fixture_bytes).hexdigest(),
            "reference_version": "483",
            "client_version": "0.339.0",
            "kaveon_image_id": image_digest,
            "cases": exact_observations(cases),
            "summary": {"passed": len(cases), "total": len(cases), "failed": 0},
        }
        with self.assertRaisesRegex(RuntimeError, "AKS in-cluster execution attestation"):
            validate_trino_client_contract_report(report, expected_image_digest=image_digest)


class ExecutionSummaryTests(unittest.TestCase):
    def test_query_admission_wait_uses_one_query_record_and_fails_closed_on_bad_values(self):
        self.assertEqual(query_admission_wait_ms({"admission_wait_ms": 0}), 0)
        self.assertEqual(query_admission_wait_ms({"admission_wait_ms": 125}), 125)
        self.assertIsNone(query_admission_wait_ms({"admission_wait_ms": True}))
        self.assertIsNone(query_admission_wait_ms({"admission_wait_ms": -1}))
        self.assertIsNone(query_admission_wait_ms({"admission_wait_ms": "125"}))
        self.assertIsNone(query_admission_wait_ms(None))

    def test_query_stage_summary_preserves_per_query_work_counters(self):
        summary = summarize_stage_execution([{
            "stage_id": 1,
            "tasks": [{"execution": {"compute_cpu_us": 17,
                                      "exchange_input_bytes": 1024,
                                      "aggregate_input_rows": 1000,
                                      "memory_peak_bytes": 2048}}],
        }])

        self.assertEqual(summary["1"]["tasks_observed"], 1)
        self.assertEqual(summary["1"]["compute_cpu_us"], 17)
        self.assertEqual(summary["1"]["exchange_input_bytes"], 1024)
        self.assertEqual(summary["1"]["aggregate_input_rows"], 1000)
        self.assertEqual(summary["1"]["memory_peak_bytes"], 2048)

    def test_numeric_resource_summary_reports_distributions_and_missing_counters(self):
        summary = summarize_numeric_metrics(
            [
                {"cpuTimeMillis": 12, "peakMemoryBytes": 2_000},
                {"cpuTimeMillis": 20, "peakMemoryBytes": None},
                {"cpuTimeMillis": True, "peakMemoryBytes": 8_000},
            ],
            ("cpuTimeMillis", "peakMemoryBytes", "spilledBytes"),
        )

        self.assertEqual(summary["cpuTimeMillis"], {
            "observations": 2, "missing": 1, "min": 12, "p50": 16,
            "p95": 20, "max": 20, "sum": 32,
        })
        self.assertEqual(summary["peakMemoryBytes"], {
            "observations": 2, "missing": 1, "min": 2_000, "p50": 5_000,
            "p95": 8_000, "max": 8_000, "sum": 10_000,
        })
        self.assertEqual(summary["spilledBytes"], {"observations": 0, "missing": 3})

    def test_case_resource_summary_normalizes_cpu_and_preserves_counter_boundaries(self):
        summary = summarize_case_resources({
            "kaveon_ms": [100.0, 110.0],
            "kaveon_execution_by_stage": {
                "0": {"tasks_observed": 2, "tasks_with_cpu": 2, "compute_cpu_us": 150,
                      "memory_peak_bytes": 90, "spill_bytes_written": 10},
                "1": {"tasks_observed": 1, "tasks_with_cpu": 1, "compute_cpu_us": 50,
                      "memory_peak_bytes": 40, "spill_bytes_written": 5},
            },
            "trino_statement_metrics": [
                {"cpuTimeMillis": 2, "peakMemoryBytes": 100, "spilledBytes": 0},
                {"cpuTimeMillis": 4, "peakMemoryBytes": 200, "spilledBytes": 10},
            ],
        })

        self.assertEqual(summary["kaveon"]["task_cpu_ms_total_observed"], 0.2)
        self.assertEqual(summary["kaveon"]["task_cpu_ms_per_statement_mean"], 0.1)
        self.assertEqual(summary["kaveon"]["max_single_task_peak_memory_bytes"], 90)
        self.assertEqual(summary["kaveon"]["spill_bytes_written_total"], 15)
        self.assertEqual(summary["trino"]["statement_statistics"]["cpuTimeMillis"]["p50"], 3)
        self.assertIn("not directly billed currency cost", summary["interpretation"])

    def test_case_resource_summary_does_not_infer_missing_cpu_coverage(self):
        summary = summarize_case_resources({
            "kaveon_ms": [100.0],
            "kaveon_execution_by_stage": {
                "0": {"tasks_observed": 2, "tasks_with_cpu": 1, "compute_cpu_us": 50},
            },
            "trino_statement_metrics": [],
        })

        self.assertFalse(summary["kaveon"]["task_cpu_coverage_complete"])
        self.assertIsNone(summary["kaveon"]["task_cpu_ms_per_statement_mean"])
        self.assertEqual(summary["kaveon"]["task_cpu_ms_total_observed"], 0.05)

    def test_aggregates_additive_counters_and_stage_peaks(self):
        target = {}
        stages = [{"stage_id": 2, "tasks": [
            {"scan": {"object_metadata_cache_hits": 3,
                       "object_store_cache_hits": 4,
                       "compressed_bytes_read": 80,
                       "remote_bytes_read": 64,
                       "read_ns": 23,
                       "max_concurrent_reader_calls": 3,
                       "batches_emitted": 4},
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
            {"scan": {"max_concurrent_reader_calls": 2,
                       "batches_emitted": 5},
             "execution": {"compute_cpu_us": 11, "exchange_input_bytes": 200,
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
        self.assertEqual(summary["scan_fields_missing"]["object_metadata_cache_hits"], 2)
        self.assertEqual(summary["object_store_cache_hits"], 8)
        self.assertEqual(summary["scan_fields_missing"]["object_store_cache_hits"], 2)
        self.assertEqual(summary["max_concurrent_reader_calls"], 3)
        self.assertEqual(summary["batches_emitted"], 18)
        self.assertEqual(summary["compressed_bytes_read"], 160)
        self.assertEqual(summary["remote_bytes_read"], 128)
        self.assertEqual(summary["read_ns"], 46)
        self.assertEqual(summary["memory_reservation_calls"], 24)
        self.assertEqual(summary["memory_reservation_bytes"], 2400)
        self.assertEqual(summary["aggregate_input_rows"], 400)
        self.assertEqual(summary["aggregate_groups_created"], 40)
        self.assertEqual(summary["aggregate_distinct_values_admitted"], 20)


class CloudRunnerPackagingTests(unittest.TestCase):
    def test_aks_runner_image_pins_and_installs_stock_trino_client_dependencies(self):
        root = Path(__file__).parent
        dockerfile = (root / "cloud_runner.Dockerfile").read_text(encoding="utf-8")
        gate_source = (root / "aks_distributed_compare.py").read_text(encoding="utf-8")
        runner_requirements = (root / "runner-requirements.txt").read_text(encoding="utf-8")
        qualification_requirements = (root / "requirements.txt").read_text(encoding="utf-8")
        def pins(text):
            return dict(line.split("==", 1) for line in text.splitlines()
                        if line and not line.startswith("#") and "==" in line)

        runner = pins(runner_requirements)
        qualification = pins(qualification_requirements)
        required = {"requests", "trino", "lz4", "orjson", "python-dateutil",
                    "pytz", "tzlocal", "zstandard"}
        self.assertTrue(required.issubset(runner))
        for package in required:
            self.assertEqual(runner[package], qualification[package], package)
        self.assertEqual(runner["trino"], "0.339.0")
        self.assertIn('expected_client_version="0.339.0"', gate_source)
        self.assertIn("COPY runner-requirements.txt", dockerfile)
        self.assertIn("--requirement /qualification/runner-requirements.txt", dockerfile)
        self.assertIn("COPY aks_504m_policy.py /qualification/aks_504m_policy.py", dockerfile)
        self.assertIn("COPY trino_client_contract.py", dockerfile)
        self.assertIn("COPY trino_result_contract.py", dockerfile)

    def test_aks_runner_entrypoint_imports_without_site_packages(self):
        qualification = Path(__file__).parent.resolve()
        code = f"import sys; sys.path.insert(0, {str(qualification)!r}); import aks_distributed_compare"
        completed = subprocess.run(
            [sys.executable, "-S", "-c", code], capture_output=True, text=True, check=False,
        )
        self.assertEqual(completed.returncode, 0, completed.stderr)


class BlobIdentityVerificationTests(unittest.TestCase):
    def manifest(self):
        return {"dataset": {
            "account": "fixturelake",
            "container": "opensource",
            "objects": [{"path": "fixture/table/part-000.parquet",
                         "sha256": "a" * 64, "content_md5": "bWQ1", "bytes": 4}],
        }}

    def test_workload_token_uses_external_lake_tenant_and_client_when_configured(self):
        from urllib.parse import parse_qs

        with tempfile.TemporaryDirectory() as directory:
            assertion = Path(directory) / "token"
            assertion.write_text("projected-assertion")
            environment = {
                "AZURE_TENANT_ID": "cluster-tenant",
                "AZURE_CLIENT_ID": "cluster-client",
                "AZURE_FEDERATED_TOKEN_FILE": str(assertion),
                "KAVEON_EXTERNAL_LAKE_TENANT_ID": "lake-tenant",
                "KAVEON_EXTERNAL_LAKE_CLIENT_ID": "lake-client",
            }
            with unittest.mock.patch.dict("os.environ", environment, clear=False), \
                    unittest.mock.patch("aks_distributed_compare.http", return_value=(200, {}, {"access_token": "token"})) as request:
                self.assertEqual(workload_identity_token(), "token")

        self.assertIn("/lake-tenant/oauth2/v2.0/token", request.call_args.args[1])
        form = parse_qs(request.call_args.args[3].decode())
        self.assertEqual(form["client_id"], ["lake-client"])
        self.assertEqual(form["client_assertion"], ["projected-assertion"])

    def test_workload_token_falls_back_to_cluster_identity_without_external_lake(self):
        from urllib.parse import parse_qs

        with tempfile.TemporaryDirectory() as directory:
            assertion = Path(directory) / "token"
            assertion.write_text("projected-assertion")
            environment = {
                "AZURE_TENANT_ID": "cluster-tenant",
                "AZURE_CLIENT_ID": "cluster-client",
                "AZURE_FEDERATED_TOKEN_FILE": str(assertion),
            }
            with unittest.mock.patch.dict("os.environ", environment, clear=False), \
                    unittest.mock.patch("aks_distributed_compare.http", return_value=(200, {}, {"access_token": "token"})) as request:
                self.assertEqual(workload_identity_token(), "token")

        self.assertIn("/cluster-tenant/oauth2/v2.0/token", request.call_args.args[1])
        form = parse_qs(request.call_args.args[3].decode())
        self.assertEqual(form["client_id"], ["cluster-client"])

    def test_workload_token_rejects_partial_external_lake_identity(self):
        with unittest.mock.patch.dict("os.environ", {
            "KAVEON_EXTERNAL_LAKE_CLIENT_ID": "lake-client",
            "KAVEON_EXTERNAL_LAKE_TENANT_ID": "",
        }, clear=False):
            with self.assertRaisesRegex(RuntimeError, "must be set together"):
                workload_identity_token()

    def test_accepts_curated_sha256_metadata_when_optional_content_md5_is_absent(self):
        headers = {"Content-Length": "4", "x-ms-meta-sha256": "a" * 64,
                   "ETag": '"etag-1"', "Last-Modified": "Mon, 30 Nov 2026 00:00:00 GMT"}
        with unittest.mock.patch("aks_distributed_compare.workload_identity_token", return_value="token"), \
                unittest.mock.patch("aks_distributed_compare.http", return_value=(200, headers, None)) as request:
            verified = verify_blobs(self.manifest())

        self.assertEqual(len(verified), 1)
        self.assertIsNone(verified[0]["remote_content_md5"])
        self.assertEqual(verified[0]["content_md5"], "bWQ1")
        self.assertEqual(verified[0]["content_md5_check"],
                         "not-present; SHA-256 metadata and length matched")
        self.assertIn("fixturelake.blob.core.windows.net/opensource/fixture/table/part-000.parquet",
                      request.call_args.args[1])
        self.assertEqual(request.call_args.args[0], "HEAD")
        self.assertEqual(request.call_args.args[2]["Authorization"], "Bearer token")
        self.assertEqual(request.call_args.args[2]["x-ms-version"], "2023-11-03")
        self.assertRegex(request.call_args.args[2]["x-ms-date"],
                         r"^[A-Z][a-z]{2}, \d{2} [A-Z][a-z]{2} \d{4} \d{2}:\d{2}:\d{2} GMT$")

    def test_rejects_present_content_md5_that_disagrees_with_manifest(self):
        headers = {"Content-Length": "4", "x-ms-meta-sha256": "a" * 64,
                   "Content-MD5": "wrong"}
        with unittest.mock.patch("aks_distributed_compare.workload_identity_token", return_value="token"), \
                unittest.mock.patch("aks_distributed_compare.http", return_value=(200, headers, None)):
            with self.assertRaisesRegex(RuntimeError, "blob identity mismatch"):
                verify_blobs(self.manifest())

    def test_stream_hashes_legacy_blob_without_sha256_metadata(self):
        headers = {"Content-Length": "4", "Content-MD5": "bWQ1",
                   "ETag": '"etag-legacy"'}
        response = unittest.mock.MagicMock()
        response.__enter__.return_value.status = 200
        response.__enter__.return_value.read.side_effect = [b"data", b""]
        manifest = self.manifest()
        manifest["dataset"]["objects"][0]["sha256"] = hashlib.sha256(b"data").hexdigest()
        with unittest.mock.patch("aks_distributed_compare.workload_identity_token", return_value="token"), \
                unittest.mock.patch("aks_distributed_compare.http", return_value=(200, headers, None)), \
                unittest.mock.patch("aks_distributed_compare.urlopen", return_value=response) as download:
            verified = verify_blobs(manifest)

        self.assertEqual(verified[0]["sha256_check"], "matched streamed object SHA-256")
        self.assertEqual(verified[0]["content_md5_check"], "matched")
        self.assertEqual(download.call_args.args[0].get_method(), "GET")
        self.assertIn("X-ms-date", download.call_args.args[0].headers)

    def test_rejects_legacy_blob_when_streamed_sha256_differs(self):
        headers = {"Content-Length": "4", "Content-MD5": "bWQ1"}
        response = unittest.mock.MagicMock()
        response.__enter__.return_value.status = 200
        response.__enter__.return_value.read.side_effect = [b"evil", b""]
        with unittest.mock.patch("aks_distributed_compare.workload_identity_token", return_value="token"), \
                unittest.mock.patch("aks_distributed_compare.http", return_value=(200, headers, None)), \
                unittest.mock.patch("aks_distributed_compare.urlopen", return_value=response):
            with self.assertRaisesRegex(RuntimeError, "blob identity mismatch"):
                verify_blobs(self.manifest())


class PerformanceTargetTests(unittest.TestCase):
    @staticmethod
    def cases():
        return [{
            "name": name,
            "passed": True,
            "kaveon_ms": [8.0] * 20,
            "trino_ms": [10.0] * 20,
        } for name in sorted(SCALE_504M_QUERY_IDS)]

    def evaluate(self, cases=None, *, ratio=1.1, throughput_passed=True):
        return evaluate_performance_target(
            "existing-504m-delta", self.cases() if cases is None else cases,
            {"passed": throughput_passed, "kaveon_over_trino": ratio},
            SCALE_504M_POLICY,
        )

    def test_504m_target_requires_all_query_latency_wins_and_higher_qps(self):
        result = self.evaluate()
        self.assertTrue(result["target_met"])
        self.assertTrue(result["all_query_median_latency_wins"])
        self.assertTrue(result["all_query_p95_latency_wins"])
        self.assertEqual(result["required_latency_samples_per_query_per_engine"], 20)

    def test_504m_parity_is_not_reported_as_an_outperformance_win(self):
        result = self.evaluate(ratio=1.0)
        self.assertFalse(result["throughput_strictly_higher"])
        self.assertFalse(result["target_met"])

    def test_504m_one_query_p95_regression_prevents_outperformance_win(self):
        cases = self.cases()
        cases[0]["kaveon_ms"] = [8.0] * 18 + [12.0, 12.0]
        result = self.evaluate(cases)
        self.assertTrue(result["all_query_median_latency_wins"])
        self.assertFalse(result["all_query_p95_latency_wins"])
        self.assertFalse(result["target_met"])

    def test_504m_missing_samples_or_query_prevents_outperformance_win(self):
        cases = self.cases()
        cases[0]["kaveon_ms"] = [8.0] * 19
        result = self.evaluate(cases)
        self.assertFalse(result["target_met"])
        cases = self.cases()[:-1]
        result = self.evaluate(cases)
        self.assertFalse(result["complete_query_corpus"])
        self.assertFalse(result["target_met"])

    def test_504m_result_failure_or_unpassed_throughput_prevents_win(self):
        cases = self.cases()
        cases[0]["passed"] = False
        self.assertFalse(self.evaluate(cases)["target_met"])
        self.assertFalse(self.evaluate(throughput_passed=False)["target_met"])

    def test_synthetic_workload_keeps_its_existing_throughput_threshold(self):
        result = evaluate_performance_target(
            "synthetic-extended", [],
            {"passed": True, "kaveon_over_trino": 1.9},
            {"target_ratio": 1.9},
        )
        self.assertTrue(result["target_met"])

    @staticmethod
    def complete_runtime_report():
        source = {"path": "events/part-0.parquet", "sha256": "a" * 64, "bytes": 123}
        return {
            "passed": True,
            "preflight": {"ready": True},
            "manifest": {"dataset": {"objects": [source]}},
            "verified_blobs": [dict(source, etag="etag")],
            "trino_client_contract": {
                "reference_version": "483", "client_version": "0.339.0",
                "summary": {"total": 42, "passed": 42, "failed": 0},
            },
            "security_boundaries": {"kaveon": True, "trino": True},
            "production_kaveon_unchanged": True,
        }

    def test_speed_win_requires_complete_runtime_integrity_evidence(self):
        report = self.complete_runtime_report()
        target = {"target_met": True}
        result = apply_runtime_qualification_gates(target, report, [])
        self.assertTrue(result["target_met"])
        self.assertTrue(all(result["runtime_integrity_gates"].values()))

    def test_preflight_check_map_is_authoritative_when_summary_is_absent(self):
        report = self.complete_runtime_report()
        report["preflight"] = {"checks": {"matched_workers": True, "pinned_image": True}}
        result = apply_runtime_qualification_gates({"target_met": True}, report, [])
        self.assertTrue(result["runtime_integrity_gates"]["preflight_ready"])
        self.assertTrue(result["target_met"])

    def test_any_failed_preflight_check_blocks_a_speed_win(self):
        report = self.complete_runtime_report()
        report["preflight"] = {"checks": {"matched_workers": True, "pinned_image": False}}
        result = apply_runtime_qualification_gates({"target_met": True}, report, [])
        self.assertFalse(result["runtime_integrity_gates"]["preflight_ready"])
        self.assertFalse(result["target_met"])

    def test_restoration_and_missing_runtime_evidence_block_a_speed_win(self):
        report = self.complete_runtime_report()
        report["preflight"]["ready"] = False
        report["production_kaveon_unchanged"] = False
        report["verified_blobs"] = []
        result = apply_runtime_qualification_gates({"target_met": True}, report, ["restore failed"])
        self.assertFalse(result["target_met"])
        self.assertFalse(result["runtime_integrity_gates"]["preflight_ready"])
        self.assertFalse(result["runtime_integrity_gates"]["all_manifest_objects_verified"])
        self.assertFalse(result["runtime_integrity_gates"]["production_kaveon_unchanged"])
        self.assertFalse(result["runtime_integrity_gates"]["benchmark_state_restored"])

    def test_runtime_gate_does_not_promote_a_losing_measurement(self):
        result = apply_runtime_qualification_gates(
            {"target_met": False}, self.complete_runtime_report(), [],
        )
        self.assertFalse(result["target_met"])
        self.assertTrue(all(result["runtime_integrity_gates"].values()))


class UserVisibleTimingBoundaryTests(unittest.TestCase):
    def test_504m_table_reference_is_rewritten_only_for_isolated_trino_schema(self):
        engine = Engines.__new__(Engines)
        engine.catalog = "bench_run_1"
        engine.schema = "usage"
        engine.manifest = {"dataset": {"table": {
            "name": "kaveon_events_enriched", "schema": "usage",
        }}}
        sql = "SELECT SUM(actions) FROM usage.kaveon_events_enriched"

        self.assertEqual(engine.query_sql("kaveon", sql), sql)
        self.assertEqual(
            engine.query_sql("trino", sql),
            "SELECT SUM(actions) FROM bench_run_1.kaveon_events_enriched",
        )

    def test_kaveon_timing_stops_before_evidence_fetch(self):
        engine = Engines.__new__(Engines)
        engine.catalog = "bench"
        engine.schema = "data"
        calls = []

        def request(method, path, body=None):
            calls.append((method, path))
            if method == "POST":
                return {"id": "query-1", "state": "FINISHED", "data": [[1]],
                        "next_uri": "/result-page"}
            if path == "/result-page":
                return {"data": [[2]], "next_uri": None}
            if path == "/v1/query/query-1":
                return {"stages": [{"stage_id": 0}]}
            raise AssertionError(f"unexpected request {method} {path}")

        engine.krequest = request
        with unittest.mock.patch("aks_distributed_compare.time.perf_counter",
                                 side_effect=[10.0, 10.25]):
            rows, stages, elapsed_ms, query_id = engine.kaveon_query(
                "SELECT 1", evidence=True, return_details=True
            )

        self.assertEqual(rows, [[1], [2]])
        self.assertEqual(stages, [{"stage_id": 0}])
        self.assertEqual(elapsed_ms, 250.0)
        self.assertEqual(query_id, "query-1")
        self.assertEqual(calls, [
            ("POST", "/v1/statement"),
            ("GET", "/result-page"),
            ("GET", "/v1/query/query-1"),
        ])

    def test_throughput_query_skips_history_evidence(self):
        engine = Engines.__new__(Engines)
        engine.catalog = "bench"
        engine.schema = "data"
        calls = []

        def request(method, path, body=None):
            calls.append((method, path))
            if method == "POST":
                return {"id": "query-2", "state": "FINISHED", "data": [[1]],
                        "next_uri": None}
            raise AssertionError(f"unexpected request {method} {path}")

        engine.krequest = request
        with unittest.mock.patch("aks_distributed_compare.time.perf_counter",
                                 side_effect=[2.0, 2.1]):
            rows, stages, elapsed_ms, query_id = engine.query_with_evidence(
                "kaveon", "SELECT 1", collect_evidence=False
            )

        self.assertEqual(rows, [[1]])
        self.assertIsNone(stages)
        self.assertAlmostEqual(elapsed_ms, 100.0)
        self.assertEqual(query_id, "query-2")
        self.assertEqual(calls, [("POST", "/v1/statement")])

    def test_query_cleanup_is_idempotent_for_an_absent_record(self):
        engine = Engines.__new__(Engines)

        def missing_query(*args, **kwargs):
            raise RuntimeError("DELETE returned HTTP 404: QUERY_NOT_FOUND")

        engine.krequest = missing_query
        engine.cleanup_query("kaveon", "already-removed")

    def test_query_cleanup_still_fails_on_non_not_found_errors(self):
        engine = Engines.__new__(Engines)

        def failed_query(*args, **kwargs):
            raise RuntimeError("DELETE returned HTTP 500: storage unavailable")

        engine.krequest = failed_query
        with self.assertRaisesRegex(RuntimeError, "HTTP 500"):
            engine.cleanup_query("kaveon", "query-3")

    def test_missing_metrics_remain_visible_as_coverage_gap(self):
        summary = merge_stage_execution({}, [{"stage_id": 4, "tasks": [{}, {"execution": None}]}])["4"]
        self.assertEqual(summary["tasks_observed"], 2)
        self.assertEqual(summary["tasks_with_metrics"], 0)
        self.assertEqual(summary["tasks_with_cpu"], 0)
        self.assertIsNone(summary["object_metadata_cache_hits"])
        self.assertEqual(summary["scan_fields_missing"]["object_metadata_cache_hits"], 2)


class TrinoResourceEvidenceTests(unittest.TestCase):
    def test_collects_terminal_statement_stats_without_an_extra_request(self):
        import aks_distributed_compare

        engine = Engines.__new__(Engines)
        engine.trino_url = "https://trino.example"
        engine.trino_authorization = "Basic test"
        engine.trino_ssl = object()
        engine.catalog = "bench"
        responses = [
            (200, {}, {"id": "query-1", "nextUri": "https://trino.example/page/1",
                       "data": [[1]], "stats": {"cpuTimeMillis": 4}}),
            (200, {}, {"id": "query-1", "data": [[2]], "stats": {
                "cpuTimeMillis": 17, "wallTimeMillis": 21, "processedRows": 2,
                "physicalInputBytes": 4096, "peakMemoryBytes": 2048,
                "spilledBytes": 0, "future_field": "ignored",
            }}),
        ]
        with unittest.mock.patch.object(aks_distributed_compare, "http", side_effect=responses) as request:
            rows, metrics, query_id = engine.trino_query("SELECT 1", return_evidence=True)

        self.assertEqual(rows, [[1], [2]])
        self.assertEqual(query_id, "query-1")
        self.assertEqual(metrics, {
            "cpuTimeMillis": 17, "wallTimeMillis": 21, "processedRows": 2,
            "physicalInputBytes": 4096, "peakMemoryBytes": 2048, "spilledBytes": 0,
        })
        self.assertEqual(request.call_count, 2)
        self.assertEqual(request.call_args_list[1].args[1], "https://trino.example/page/1")

    def test_trino_resource_metrics_do_not_extend_the_measured_boundary(self):
        engine = Engines.__new__(Engines)
        engine.query_sql = lambda _engine, sql: sql
        calls = []

        def query(sql, return_evidence=False):
            calls.append((sql, return_evidence))
            return [[1]], {"cpuTimeMillis": 7}, "query-2"

        engine.trino_query = query
        import aks_distributed_compare
        with unittest.mock.patch.object(aks_distributed_compare.time, "perf_counter",
                                       side_effect=[3.0, 3.2]):
            rows, metrics, elapsed_ms, query_id = engine.query_with_evidence(
                "trino", "SELECT 1", collect_evidence=False
            )

        self.assertEqual(rows, [[1]])
        self.assertEqual(metrics, {"cpuTimeMillis": 7})
        self.assertAlmostEqual(elapsed_ms, 200.0)
        self.assertEqual(query_id, "query-2")
        self.assertEqual(calls, [("SELECT 1", True)])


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


class ProductionIsolationTests(unittest.TestCase):
    def test_load_guard_recognizes_queued_and_running_production_work(self):
        self.assertEqual(
            active_query_ids([
                {"id": "q1", "state": "RUNNING"},
                {"id": "q2", "state": "QUEUED"},
                {"id": "q3", "state": "FINISHED"},
            ]),
            ["q1", "q2"],
        )

    def test_refuses_live_production_statefulsets(self):
        names = {"kaveon_coordinator": "kaveon-coordinator",
                 "kaveon_worker": "kaveon-worker"}
        with self.assertRaisesRegex(RuntimeError, "production StatefulSet"):
            validate_isolated_targets(
                names, {"coordinator": "kaveon-coordinator", "worker": "kaveon-worker"}
            )

    def test_requires_explicitly_named_benchmark_release(self):
        names = {"kaveon_coordinator": "kaveon-coordinator-qualification",
                 "kaveon_worker": "kaveon-worker-qualification"}
        with self.assertRaisesRegex(RuntimeError, "named with 'benchmark'"):
            validate_isolated_targets(
                names, {"coordinator": "kaveon-coordinator", "worker": "kaveon-worker"}
            )

    def test_captures_production_identity_and_fails_if_not_ready(self):
        class Kube:
            def __init__(self, ready):
                self.ready = ready

            def statefulset(self, name):
                return {"metadata": {"uid": name + "-uid", "generation": 3},
                        "spec": {"replicas": 2, "template": {"labels": {"app": name}}},
                        "status": {"readyReplicas": self.ready}}

        names = {"coordinator": "kaveon-coordinator", "worker": "kaveon-worker"}
        snapshot = production_state(Kube(2), names)
        self.assertEqual(snapshot["worker"]["replicas"], 2)
        self.assertEqual(len(snapshot["worker"]["template_sha256"]), 64)
        with self.assertRaisesRegex(RuntimeError, "refusing benchmark"):
            production_state(Kube(1), names)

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


class MergedTopologyReadinessTests(unittest.TestCase):
    @staticmethod
    def _statefulset(replicas, image, resources, selector):
        return {"spec": {"replicas": replicas, "template": {"spec": {
            "nodeSelector": selector, "containers": [{"image": image, "resources": resources}]
        }}}}

    @staticmethod
    def _node(name, pool, workload, ready=True):
        return {"metadata": {"name": name, "labels": {
            "kubernetes.azure.com/agentpool": pool,
            "workload": workload,
            "node.kubernetes.io/instance-type": "Standard_D4s_v5",
        }}, "status": {"conditions": [{"type": "Ready", "status": "True" if ready else "False"}]}}

    def _kube(self, worker_ready=True, system_ready=True):
        digest = "sha256:" + "a" * 64
        coord = {"requests": {"cpu": "1", "memory": "1Gi"}, "limits": {"cpu": "1", "memory": "1Gi"}}
        worker = {"requests": {"cpu": "2", "memory": "2Gi"}, "limits": {"cpu": "2", "memory": "2Gi"}}

        class Kube:
            namespace = "kaveon"

            def statefulset(inner, name):
                image = "acr/kaveon@" + digest if name.startswith("kaveon") else "trinodb/trino@sha256:" + "b" * 64
                role = "coordinator" if "coordinator" in name else "worker"
                resources = coord if role == "coordinator" else worker
                selector = {"workload": "kaveon-benchmark-coordinator" if role == "coordinator"
                            else "kaveon-benchmark-worker"}
                replicas = 0 if name.startswith("trino") else (1 if name.endswith("coordinator") else 2)
                return MergedTopologyReadinessTests._statefulset(replicas, image, resources, selector)

            def nodes(inner):
                return [
                    MergedTopologyReadinessTests._node("system-0", "system", "system", system_ready),
                    MergedTopologyReadinessTests._node("coord-0", "benchmark-coordinator", "kaveon-benchmark-coordinator"),
                    MergedTopologyReadinessTests._node("worker-0", "benchmark-workers", "kaveon-benchmark-worker", worker_ready),
                    MergedTopologyReadinessTests._node("worker-1", "benchmark-workers", "kaveon-benchmark-worker", worker_ready),
                ]

        return Kube(), digest

    @unittest.mock.patch.dict("os.environ", {
        "EXPECTED_COORDINATOR_NODE_LABEL": "workload",
        "EXPECTED_COORDINATOR_NODE_VALUE": "kaveon-benchmark-coordinator",
        "EXPECTED_WORKER_NODE_LABEL": "workload",
        "EXPECTED_WORKER_NODE_VALUE": "kaveon-benchmark-worker",
    })
    def test_ready_multi_node_system_and_benchmark_pools_are_accepted(self):
        kube, digest = self._kube()
        result = validate_topology(kube, {
            "kaveon_coordinator": "kaveon-coordinator", "kaveon_worker": "kaveon-worker",
            "trino_coordinator": "trino-coordinator", "trino_worker": "trino-worker",
        }, 2, digest)
        self.assertTrue(result["checks"]["system_pool_ready"])
        self.assertTrue(result["checks"]["benchmark_coordinator_ready"])
        self.assertTrue(result["checks"]["worker_nodes_ready_match_declared_topology"])
        self.assertEqual(result["worker_node_count"], 2)

    @unittest.mock.patch.dict("os.environ", {
        "EXPECTED_COORDINATOR_NODE_LABEL": "workload",
        "EXPECTED_COORDINATOR_NODE_VALUE": "kaveon-benchmark-coordinator",
        "EXPECTED_WORKER_NODE_LABEL": "workload",
        "EXPECTED_WORKER_NODE_VALUE": "kaveon-benchmark-worker",
    })
    def test_unready_worker_fails_preflight(self):
        kube, digest = self._kube(worker_ready=False)
        with self.assertRaisesRegex(RuntimeError, "worker_nodes_ready_match_declared_topology"):
            validate_topology(kube, {
                "kaveon_coordinator": "kaveon-coordinator", "kaveon_worker": "kaveon-worker",
                "trino_coordinator": "trino-coordinator", "trino_worker": "trino-worker",
            }, 2, digest)


if __name__ == "__main__":
    unittest.main()
