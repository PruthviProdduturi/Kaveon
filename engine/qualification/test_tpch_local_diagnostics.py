"""Tests for local Engine planning-diagnostic capture."""
from pathlib import Path
import sys
import unittest
from types import SimpleNamespace
from unittest.mock import Mock, patch
from urllib.parse import urlsplit

sys.path.insert(0, str(Path(__file__).parent))

import tpch_local_differential as local
import tpch_trino_parity as parity


class TpchLocalDiagnosticsTests(unittest.TestCase):
    def test_query_record_summary_keeps_id_state_and_optional_phase_timings(self):
        summary = parity.summarize_kaveon_query_record({
            "state": "CANCELED",
            "timings": {
                "planning_us": 5_000_000,
                "planning_phases": {
                    "binding_us": 100,
                    "source_analysis_us": 4_000_000,
                    "optimizer_us": 20,
                    "physical_planning_us": None,
                },
            },
        }, "query-123")
        self.assertEqual(summary["query_id"], "query-123")
        self.assertEqual(summary["state"], "CANCELED")
        self.assertEqual(summary["planning_us"], 5_000_000)
        self.assertEqual(summary["planning_phases"]["source_analysis_us"], 4_000_000)

    def test_query_record_summary_preserves_missing_optional_timings_as_none(self):
        summary = parity.summarize_kaveon_query_record({"state": "RUNNING"}, "query-456")
        self.assertEqual(summary, {
            "query_id": "query-456",
            "state": "RUNNING",
            "elapsed_ms": None,
            "admission_wait_ms": None,
            "row_count": None,
            "timings": {
                "analysis_us": None,
                "planning_us": None,
                "execution_us": None,
                "result_serialization_us": None,
            },
            "planning_us": None,
            "planning_phases": None,
        })

    def test_query_record_summary_keeps_distributed_stage_and_exchange_diagnostics(self):
        summary = parity.summarize_kaveon_query_record({
            "state": "FINISHED",
            "elapsed_ms": 19000,
            "admission_wait_ms": 0,
            "row_count": 3,
            "timings": {
                "analysis_us": 9000,
                "planning_us": 10000,
                "execution_us": 18000000,
                "result_serialization_us": 2000,
            },
            "stages": [{
                "stage_id": 1,
                "operator": "FinalAggregate",
                "state": "FINISHED",
                "task_count": 1,
                "completed_tasks": 1,
                "elapsed_us": 18000000,
                "tasks": [{
                    "node_id": "worker-1",
                    "elapsed_us": 17000000,
                    "output_rows": 3,
                    "execution": {
                        "compute_wall_us": 100,
                        "exchange_fetch_us": 12000,
                        "not_captured": "omit",
                    },
                }],
            }],
        }, "query-telemetry")
        self.assertEqual(summary["elapsed_ms"], 19000)
        self.assertEqual(summary["timings"]["execution_us"], 18000000)
        self.assertEqual(summary["stages"][0]["operator"], "FinalAggregate")
        self.assertEqual(summary["stages"][0]["tasks"][0]["node_id"], "worker-1")
        self.assertEqual(summary["stages"][0]["tasks"][0]["execution"], {
            "compute_wall_us": 100,
            "exchange_fetch_us": 12000,
        })

    def test_query_id_extraction_works_for_active_and_retained_client_fields(self):
        self.assertEqual(
            parity.extract_query_id(SimpleNamespace(_query=SimpleNamespace(query_id="active-id"))),
            "active-id",
        )
        self.assertEqual(
            parity.extract_query_id(SimpleNamespace(_query=SimpleNamespace(_query_id="retained-id"))),
            "retained-id",
        )
        self.assertIsNone(parity.extract_query_id(SimpleNamespace()))

    def test_query_record_fetch_uses_loopback_query_endpoint(self):
        response = Mock()
        response.json.return_value = {"state": "FINISHED", "timings": {"planning_us": 20}}
        origin = urlsplit("http://127.0.0.1:8081")
        with patch.object(local.requests, "get", return_value=response) as get:
            summary = parity.fetch_kaveon_query_diagnostics(origin, "query-789")
        get.assert_called_once_with("http://127.0.0.1:8081/v1/query/query-789", timeout=3)
        self.assertEqual(summary["planning_us"], 20)
        self.assertIsNone(summary["planning_phases"])

    def test_query_id_can_be_recovered_from_local_history_after_client_error(self):
        response = Mock()
        response.json.return_value = [
            {"id": "other-source", "sql": "SELECT 1", "submitted_at_ms": 30,
             "context": {"source": "someone-else"}},
            {"id": "older", "sql": "SELECT 1", "submitted_at_ms": 40,
             "context": {"source": "kaveon-tpch-trino-parity"}},
            {"id": "newest", "sql": "SELECT 1", "submitted_at_ms": 50,
             "context": {"source": "kaveon-tpch-trino-parity"}},
        ]
        origin = urlsplit("http://127.0.0.1:8081")
        with patch.object(parity.requests, "get", return_value=response) as get:
            query_id = parity.find_kaveon_query_id(
                origin, "SELECT 1", "kaveon-tpch-trino-parity"
            )
        get.assert_called_once_with("http://127.0.0.1:8081/v1/query", timeout=3)
        self.assertEqual(query_id, "newest")

    def test_client_error_still_attaches_query_id_and_available_engine_timings(self):
        class Cursor:
            _query = Mock(query_id="q2-query-id")

            def execute(self, _sql):
                raise RuntimeError("client canceled while waiting")

            def close(self):
                pass

        class Connection:
            def cursor(self):
                return Cursor()

            def close(self):
                pass

        response = Mock()
        response.json.return_value = {
            "state": "CANCELED",
            "timings": {
                "planning_us": 31_000_000,
                "planning_phases": {"source_analysis_us": 30_500_000},
            },
        }
        with patch.object(parity, "connect", return_value=Connection()) as connect, \
                patch.object(parity.requests, "get", return_value=response):
            outcome = parity.run_query(
                urlsplit("http://127.0.0.1:8081"), "SELECT 1",
                catalog="kaveon", schema="default", token=None, ordered=True,
                capture_query_diagnostics=True,
                request_timeout=7,
                session_properties={"result_cache": "false"},
            )
        self.assertEqual(connect.call_args.kwargs["request_timeout"], 7)
        self.assertEqual(connect.call_args.kwargs["session_properties"], {"result_cache": "false"})
        self.assertEqual(outcome["client_error"]["name"], "RuntimeError")
        self.assertEqual(outcome["query_diagnostics"]["query_id"], "q2-query-id")
        self.assertEqual(
            outcome["query_diagnostics"]["planning_phases"]["source_analysis_us"],
            30_500_000,
        )

    def test_disposable_engine_receives_opt_in_timing_environment(self):
        with patch.object(local, "docker") as docker:
            local.start_kaveon("engine-diagnostic-test", "image:test", 8081,
                               Path("config.toml"), Path("data"))
        args = docker.call_args.args
        self.assertIn("KAVEON_PLANNING_PHASE_TIMINGS=1", args)

    def test_distributed_runner_waits_for_workers_to_adopt_registered_catalog(self):
        response = Mock()
        response.json.return_value = {"active_workers": 2, "compatible_workers": 2}
        with patch.object(local.requests, "get", return_value=response) as get:
            elapsed_ms = local.wait_catalog_sync("http://127.0.0.1:8081", 2)
        get.assert_called_once_with("http://127.0.0.1:8081/v1/cluster", timeout=3)
        self.assertGreaterEqual(elapsed_ms, 0)


if __name__ == "__main__":
    unittest.main()
