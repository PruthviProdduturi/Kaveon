"""Focused tests for the isolated Parquet range projection diagnostic."""
from __future__ import annotations

import json
from pathlib import Path
import tempfile
import unittest

import pyarrow as pa
import pyarrow.parquet as pq

from parquet_range_gap_diagnostic import (
    analyze_delta_table,
    delta_snapshot,
    project_coalescing,
    selected_column_chunk_ranges,
)


def write_delta_add(root: Path, version: int, filename: str) -> None:
    file_path = root / filename
    metadata = pq.read_metadata(file_path)
    action = {
        "add": {
            "path": filename,
            "size": file_path.stat().st_size,
            "stats": json.dumps({"numRecords": metadata.num_rows}),
        }
    }
    (root / "_delta_log" / f"{version:020}.json").write_text(
        json.dumps(action) + "\n", encoding="utf-8"
    )


class CoalescingProjectionTests(unittest.TestCase):
    def test_projects_only_the_gaps_that_fit_the_threshold(self):
        ranges = [(0, 10, "a"), (15, 20, "b"), (50, 60, "c")]

        projected = project_coalescing(ranges, 5)

        self.assertEqual(projected["selected_chunk_bytes"], 25)
        self.assertEqual(projected["projected_bytes_read"], 30)
        self.assertEqual(projected["projected_extra_bytes"], 5)
        self.assertEqual(projected["logical_ranges_after_merge"], 2)
        self.assertEqual(projected["all_intervening_gap_bytes"], 35)

    def test_merges_touching_extents_and_does_not_double_count_overlap(self):
        self.assertEqual(project_coalescing([(8, 12, "b"), (0, 8, "a")], 0)["projected_bytes_read"], 12)
        with self.assertRaisesRegex(ValueError, "Overlapping"):
            project_coalescing([(0, 10, "a"), (9, 12, "b")], 0)

    def test_rejects_negative_threshold_and_invalid_range(self):
        with self.assertRaisesRegex(ValueError, "threshold"):
            project_coalescing([], -1)
        with self.assertRaisesRegex(ValueError, "Invalid byte range"):
            project_coalescing([(4, 3, "bad")], 0)


class DeltaMetadataDiagnosticTests(unittest.TestCase):
    def make_table(self, root: Path) -> None:
        (root / "_delta_log").mkdir(parents=True)
        schema = pa.schema([("country", pa.string()), ("actions", pa.int64()), ("unused", pa.string())])
        first = pa.table({"country": ["a", "b", "c", "d"],
                          "actions": [1, 2, 3, 4], "unused": ["x" * 100] * 4}, schema=schema)
        second = pa.table({"country": ["e", "f"], "actions": [5, 6], "unused": ["y" * 100] * 2}, schema=schema)
        pq.write_table(first, root / "old.parquet", row_group_size=2, compression="NONE")
        pq.write_table(second, root / "active.parquet", row_group_size=1, compression="NONE")
        write_delta_add(root, 0, "old.parquet")
        (root / "_delta_log" / f"{1:020}.json").write_text(
            json.dumps({"remove": {"path": "old.parquet"}}) + "\n" +
            json.dumps({"add": {"path": "active.parquet", "size": (root / "active.parquet").stat().st_size,
                         "stats": json.dumps({"numRecords": 2})}}) + "\n",
            encoding="utf-8",
        )

    def test_delta_replay_and_column_chunk_projection_are_read_only(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self.make_table(root)

            snapshot = delta_snapshot(root)
            report = analyze_delta_table(root, ["country", "actions"], thresholds=[0, 1024])

            self.assertEqual(snapshot["active_file_count"], 1)
            self.assertEqual(snapshot["active_rows_from_footers"], 2)
            self.assertEqual([item["path"] for item in snapshot["files"]], ["active.parquet"])
            self.assertEqual(report["snapshot"]["active_file_manifest_sha256"], snapshot["active_file_manifest_sha256"])
            self.assertFalse(report["observed_runtime_reads"])
            self.assertEqual(report["summary"]["selected_chunk_count"], 4)
            self.assertGreater(report["summary"]["adjacent_gap_bytes"], 0)
            self.assertLessEqual(
                report["coalescing_projections"][0]["projected_bytes_read"],
                report["coalescing_projections"][1]["projected_bytes_read"],
            )
            self.assertTrue((root / "old.parquet").exists())

    def test_unknown_selected_column_fails_closed(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self.make_table(root)
            with self.assertRaisesRegex(ValueError, "missing from Parquet schema"):
                selected_column_chunk_ranges(root / "active.parquet", "active.parquet", {"not_a_column"})

    def test_delta_path_traversal_is_rejected(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "_delta_log").mkdir()
            (root / "_delta_log" / f"{0:020}.json").write_text(
                json.dumps({"add": {"path": "../outside.parquet"}}) + "\n", encoding="utf-8"
            )
            with self.assertRaisesRegex(ValueError, "Unsafe Delta data path"):
                delta_snapshot(root)

    def test_missing_json_commit_fails_instead_of_claiming_partial_snapshot(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "_delta_log").mkdir()
            (root / "_delta_log" / f"{0:020}.json").write_text("{}\n", encoding="utf-8")
            (root / "_delta_log" / f"{2:020}.json").write_text("{}\n", encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "not contiguous"):
                delta_snapshot(root)


if __name__ == "__main__":
    unittest.main()
