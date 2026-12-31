import tempfile
from pathlib import Path
import subprocess
import sys
import unittest
from unittest.mock import patch

from engine.qualification import distributed_504m
from engine.qualification.distributed_504m import (
    execution_path_is_qualified,
    mixed_workload_assignment,
    validate_existing_trino_lake_mount,
)


class LoadReliabilityTests(unittest.TestCase):
    def test_exchange_counters_require_all_tasks_and_both_directions(self):
        tasks = [{"execution": {"exchange_input_bytes": 0, "exchange_output_bytes": 80}},
                 {"execution": {"exchange_input_bytes": 80, "exchange_output_bytes": 20}},
                 {"execution": {"exchange_input_bytes": 20, "exchange_output_bytes": 0}}]
        report = {"task_count": 3, "tasks": tasks}
        totals = distributed_504m.exchange_payload_totals
        self.assertEqual(totals(report), {"exchange_input_bytes": 100, "exchange_output_bytes": 100})
        self.assertIsNone(totals(dict(report, tasks_truncated=1)))
        self.assertIsNone(totals(dict(report, task_count=4)))
        tasks[1]["execution"]["exchange_input_bytes"] = 7
        self.assertEqual(totals(report)["exchange_input_bytes"], 27)
        del tasks[1]["execution"]["exchange_input_bytes"]
        self.assertIsNone(totals(report))

    def test_matched_scale_out_doubles_workers_without_changing_worker_limits(self):
        small = distributed_504m.node_shape(2, .5, 1)
        large = distributed_504m.node_shape(4, 1, 2, capacity=2)
        for key, total in [("cpus", 4), ("memory_bytes", 8 * 1024**3)]:
            self.assertEqual(sum(node[key] for node in small), total)
            self.assertEqual(sum(node[key] for node in large), total * 2)
            self.assertEqual({node[key] for node in small[1:] + large[1:]}, {small[1][key]})
        with self.assertRaises(ValueError):
            distributed_504m.node_shape(2, .5, 1, capacity=3)

    def test_runtime_checks_identity_restart_and_oom_without_saving_environment(self):
        for key, value in [("Id", "other"), ("RestartCount", 1), ("StartedAt", "later"),
                           ("Status", "exited"), ("OOMKilled", True)]:
            node = {"Id": "first", "RestartCount": 0, "Config": {"Env": ["private"]},
                    "State": {"StartedAt": "initial", "Status": "running", "OOMKilled": False}}
            report = {}
            with self.subTest(key=key), patch.object(distributed_504m, "docker_json", return_value=[node]):
                distributed_504m.check_runtime(report, ["worker"])
                distributed_504m.check_runtime(report, ["worker"])
                self.assertNotIn("private", str(report))
                target = node if key in node else node["State"]
                target[key] = value
                with self.assertRaisesRegex(RuntimeError, "worker"):
                    distributed_504m.check_runtime(report, ["worker"])

    def test_pool_uses_total_wall_time_and_does_not_hide_failed_requests(self):
        batches = [
            {"requests": 10, "successful_exact_requests": 10, "request_latency_ms": [1] * 10,
             "batch_wall_ms_including_result_release": 100},
            {"requests": 10, "successful_exact_requests": 10, "request_latency_ms": [5] * 9 + [800],
             "batch_wall_ms_including_result_release": 900},
        ]
        result = distributed_504m.pooled_load_metrics(batches)
        self.assertEqual(result["end_to_end_exact_qps"], 20)
        self.assertEqual((result["p95_ms"], result["p99_ms"]), (5, 800))
        batches[1]["successful_exact_requests"] = 9
        result = distributed_504m.pooled_load_metrics(batches)
        self.assertIsNone(result["p95_ms"])
        self.assertEqual(result["failed_or_mismatched"], 1)
        self.assertEqual(result["end_to_end_exact_qps"], 19)


class ExecutionPathQualificationTests(unittest.TestCase):
    def test_distributed_path_requires_a_stage_and_task(self):
        self.assertTrue(execution_path_is_qualified(
            {"execution_mode": "distributed", "stage_count": 1, "task_count": 2},
            metadata_count_fast_path=False,
            allow_context_result=False,
        ))
        self.assertFalse(execution_path_is_qualified(
            {"execution_mode": "distributed", "stage_count": 0, "task_count": 0},
            metadata_count_fast_path=False,
            allow_context_result=True,
        ))

    def test_context_path_requires_explicit_opt_in(self):
        telemetry = {"execution_mode": "context", "stage_count": 0, "task_count": 0}

        self.assertFalse(execution_path_is_qualified(
            telemetry,
            metadata_count_fast_path=False,
            allow_context_result=False,
        ))
        self.assertTrue(execution_path_is_qualified(
            telemetry,
            metadata_count_fast_path=False,
            allow_context_result=True,
        ))

    def test_verified_metadata_count_remains_a_separate_qualified_path(self):
        self.assertTrue(execution_path_is_qualified(
            {"execution_mode": "coordinator", "stage_count": 0, "task_count": 0},
            metadata_count_fast_path=True,
            allow_context_result=False,
        ))


class MixedWorkloadAssignmentTests(unittest.TestCase):
    def test_fixture_keeps_the_historical_four_worker_filtered_grouping_repro(self):
        spec = distributed_504m.fixture_query_specs()["filtered_grouped_surface_day_repro"]

        self.assertEqual(
            spec["sql"],
            "SELECT surface, SUM(actions) AS a "
            "FROM usage.kaveon_events_enriched "
            "WHERE event_date = DATE '2026-07-04' "
            "GROUP BY surface ORDER BY surface",
        )

    def test_distributed_fixture_includes_distinct_user_shape(self):
        specs = distributed_504m.fixture_query_specs()

        self.assertIn("count_distinct_user_id", specs)
        self.assertEqual(
            specs["distinct_users_by_surface"]["sql"],
            "SELECT surface, COUNT(DISTINCT user_id) AS distinct_users "
            "FROM usage.kaveon_events_enriched GROUP BY surface ORDER BY surface",
        )
        self.assertEqual(
            specs["count_distinct_user_id"]["sql"],
            "SELECT COUNT(DISTINCT user_id) AS distinct_users "
            "FROM usage.kaveon_events_enriched",
        )

    def test_checksum_keeps_row_counts_and_deterministic_group_order(self):
        spec = distributed_504m.fixture_query_specs()["checksum_by_surface"]
        self.assertEqual(
            spec["sql"],
            "SELECT surface, COUNT(*) AS n, to_hex(checksum(user_id)) AS digest "
            "FROM usage.kaveon_events_enriched GROUP BY surface ORDER BY surface",
        )

    def test_rotates_query_mix_between_concurrent_rounds(self):
        queries = ["one_day", "sum_by_surface", "sum_by_pair"]

        self.assertEqual(
            mixed_workload_assignment(queries, clients=4, repetition=0),
            ["one_day", "sum_by_surface", "sum_by_pair", "one_day"],
        )
        self.assertEqual(
            mixed_workload_assignment(queries, clients=4, repetition=1),
            ["sum_by_surface", "sum_by_pair", "one_day", "sum_by_surface"],
        )

    def test_rejects_empty_or_invalid_round(self):
        with self.assertRaisesRegex(ValueError, "at least one"):
            mixed_workload_assignment([], clients=4, repetition=0)
        with self.assertRaisesRegex(ValueError, "clients must be positive"):
            mixed_workload_assignment(["one_day"], clients=0, repetition=0)

    def test_cli_rejects_repeated_serial_query_ids(self):
        completed = subprocess.run(
            [
                sys.executable,
                str(Path(distributed_504m.__file__).resolve()),
                "--docker-image", "qualification-test-image",
                "--output", str(Path(tempfile.gettempdir()) / "unused-qualification-report"),
                "--query-id", "sum_by_pair",
                "--query-id", "one_day",
            ],
            capture_output=True,
            text=True,
            check=False,
        )

        self.assertEqual(completed.returncode, 2)
        self.assertIn("--query-id may be supplied once", completed.stderr)

    def test_cli_rejects_conflicting_fixed_and_adaptive_parquet_buffers(self):
        completed = subprocess.run(
            [
                sys.executable,
                str(Path(distributed_504m.__file__).resolve()),
                "--docker-image", "qualification-test-image",
                "--output", str(Path(tempfile.gettempdir()) / "unused-qualification-report"),
                "--local-parquet-buffer-capacity", "8192",
                "--adaptive-local-parquet-buffer",
            ],
            capture_output=True,
            text=True,
            check=False,
        )

        self.assertEqual(completed.returncode, 2)
        self.assertIn("not allowed with argument", completed.stderr)


class ExistingTrinoLakeMountTests(unittest.TestCase):
    def test_accepts_the_current_checkout_read_only_mount(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            info = {"Mounts": [{
                "Type": "bind", "Source": str(root),
                "Destination": "/qualification-lake", "RW": False,
            }]}

            mount = validate_existing_trino_lake_mount(info, root)

            self.assertEqual(mount["source"], str(root.resolve()))
            self.assertTrue(mount["read_only"])

    def test_refuses_a_mount_from_another_checkout(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            expected = root / "current"
            other = root / "other"
            expected.mkdir()
            other.mkdir()
            info = {"Mounts": [{
                "Type": "bind", "Source": str(other),
                "Destination": "/qualification-lake", "RW": False,
            }]}

            with self.assertRaisesRegex(RuntimeError, "different checkout"):
                validate_existing_trino_lake_mount(info, expected)

    def test_refuses_a_writable_lake_mount(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            info = {"Mounts": [{
                "Type": "bind", "Source": str(root),
                "Destination": "/qualification-lake", "RW": True,
            }]}

            with self.assertRaisesRegex(RuntimeError, "read-only host bind"):
                validate_existing_trino_lake_mount(info, root)

    def test_refuses_a_missing_lake_mount(self):
        with tempfile.TemporaryDirectory() as directory:
            with self.assertRaisesRegex(RuntimeError, "read-only host bind"):
                validate_existing_trino_lake_mount({"Mounts": []}, Path(directory))


if __name__ == "__main__":
    unittest.main()
