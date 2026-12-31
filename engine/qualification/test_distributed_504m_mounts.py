import tempfile
from pathlib import Path
import subprocess
import sys
import unittest

from engine.qualification import distributed_504m
from engine.qualification.distributed_504m import (
    execution_path_is_qualified,
    mixed_workload_assignment,
    validate_existing_trino_lake_mount,
)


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
            specs["count_distinct_user_id"]["sql"],
            "SELECT COUNT(DISTINCT user_id) AS distinct_users "
            "FROM usage.kaveon_events_enriched",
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
