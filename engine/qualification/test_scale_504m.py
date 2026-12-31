import argparse
import json
from pathlib import Path
import tempfile
import unittest

import pyarrow as pa
import pyarrow.parquet as pq

from local_parquet_buffer_compare import FIXED_CAPACITY
from scale_504m import (
    atomic_write_json,
    delta_snapshot,
    direct_local_delta_sum_shape,
    local_delta_reader_configuration,
    local_parquet_buffer_capacity,
    DEFAULT_LOCAL_PARQUET_BUFFER_CAPACITY,
    parquet_range_diagnostics,
    parse_cgroup_snapshot,
    read_schema,
    resource_delta,
    stage_hardlinks,
    trino_lake_host_root,
)


class TrinoLakeMountTests(unittest.TestCase):
    def test_uses_trino_mount_source_when_runner_is_in_another_worktree(self):
        with tempfile.TemporaryDirectory() as directory:
            info = {"Mounts": [{
                "Type": "bind",
                "Source": directory,
                "Destination": "/qualification-lake",
            }]}
            self.assertEqual(trino_lake_host_root(info), Path(directory).resolve())

    def test_rejects_missing_or_non_host_mount_before_staging(self):
        with self.assertRaisesRegex(RuntimeError, "exactly one /qualification-lake"):
            trino_lake_host_root({"Mounts": []})
        info = {"Mounts": [{
            "Type": "volume",
            "Source": "qualification-lake",
            "Destination": "/qualification-lake",
        }]}
        with self.assertRaisesRegex(RuntimeError, "host bind mount"):
            trino_lake_host_root(info)


class LocalDeltaReaderConfigurationTests(unittest.TestCase):
    schema = [
        {"name": "country", "sql_type": "VARCHAR"},
        {"name": "surface", "sql_type": "VARCHAR"},
        {"name": "actions", "sql_type": "BIGINT"},
    ]

    def test_recognizes_supported_direct_sum_shapes_without_claiming_plan_observation(self):
        self.assertTrue(direct_local_delta_sum_shape(
            'SELECT country, SUM(actions) AS a FROM usage.events GROUP BY country ORDER BY a DESC LIMIT 50',
            self.schema,
        ))
        self.assertTrue(direct_local_delta_sum_shape(
            'SELECT SUM(actions) AS "Total actions" FROM usage.events', self.schema,
        ))
        self.assertTrue(direct_local_delta_sum_shape(
            'SELECT surface, SUM(actions) FROM usage.events WHERE country = \'US\' GROUP BY surface',
            self.schema,
        ))
        self.assertFalse(direct_local_delta_sum_shape(
            'SELECT surface, SUM(actions) FROM usage.events WHERE lower(country) = \'us\' GROUP BY surface',
            self.schema,
        ))
        self.assertTrue(direct_local_delta_sum_shape(
            'SELECT country, surface, SUM(actions) FROM usage.events GROUP BY country, surface',
            self.schema,
        ))
        self.assertFalse(direct_local_delta_sum_shape(
            'SELECT country, surface, SUM(actions) FROM usage.events GROUP BY surface, country',
            self.schema,
        ))
        self.assertFalse(direct_local_delta_sum_shape(
            'SELECT country, SUM(actions) FROM usage.events GROUP BY country',
            [{"name": "country", "sql_type": "VARCHAR"}, {"name": "actions", "sql_type": "DOUBLE"}],
        ))

    def test_filtered_f03_shape_is_reported_as_a_direct_sum_candidate(self):
        schema = self.schema + [{"name": "region", "sql_type": "VARCHAR"},
                                {"name": "queries_run", "sql_type": "BIGINT"}]
        self.assertTrue(direct_local_delta_sum_shape(
            'SELECT country, SUM(queries_run) AS "Queries run" '
            "FROM usage.events WHERE region = 'Europe' GROUP BY country "
            'ORDER BY "Queries run" DESC LIMIT 50',
            schema,
        ))

    def test_reader_configuration_records_requested_cap_and_eligibility(self):
        report = local_delta_reader_configuration(
            local_parallelism=4,
            requested_readers=4,
            file_count=126,
            direct_sum_shape_eligible=True,
            parallel_aggregation=False,
        )
        self.assertEqual(report["local_parallelism"], 4)
        self.assertEqual(report["local_delta_parallel_readers_requested"], 4)
        self.assertEqual(report["active_delta_file_count"], 126)
        self.assertEqual(report["configured_reader_cap"], 4)
        self.assertTrue(report["direct_local_delta_parallel_read_configured_eligible"])
        self.assertFalse(report["local_delta_parallel_aggregation_enabled"])
        self.assertFalse(report["thread_activity_observed"])

    def test_reader_cap_is_independent_of_cpu_parallelism_and_limited_by_files(self):
        more_readers_than_cpu_lanes = local_delta_reader_configuration(
            local_parallelism=2, requested_readers=4, file_count=126,
            direct_sum_shape_eligible=True, parallel_aggregation=True,
        )
        limited_files = local_delta_reader_configuration(
            local_parallelism=2, requested_readers=4, file_count=1,
            direct_sum_shape_eligible=True, parallel_aggregation=False,
        )
        self.assertEqual(more_readers_than_cpu_lanes["configured_reader_cap"], 4)
        self.assertTrue(more_readers_than_cpu_lanes["reader_cap_independent_of_cpu_parallelism"])
        self.assertTrue(more_readers_than_cpu_lanes["direct_local_delta_parallel_read_configured_eligible"])
        self.assertEqual(limited_files["configured_reader_cap"], 1)
        self.assertFalse(limited_files["direct_local_delta_reader_file_count_eligible"])
        self.assertFalse(limited_files["direct_local_delta_parallel_read_configured_eligible"])
        over_cap_readers = local_delta_reader_configuration(
            local_parallelism=4, requested_readers=8, file_count=126,
            direct_sum_shape_eligible=True, parallel_aggregation=True,
        )
        self.assertEqual(over_cap_readers["configured_reader_cap"], 4)

    def test_parquet_buffer_capacity_is_bounded_and_defaults_to_current_size(self):
        self.assertEqual(DEFAULT_LOCAL_PARQUET_BUFFER_CAPACITY, 32_768)
        self.assertEqual(local_parquet_buffer_capacity(0), 0)
        self.assertEqual(local_parquet_buffer_capacity(512), 512)
        self.assertEqual(local_parquet_buffer_capacity(1_024), 1_024)
        self.assertEqual(local_parquet_buffer_capacity(8_192), 8_192)
        self.assertEqual(local_parquet_buffer_capacity(16_384), 16_384)
        self.assertEqual(local_parquet_buffer_capacity(24_576), 24_576)
        self.assertEqual(local_parquet_buffer_capacity(32_768), 32_768)
        self.assertEqual(local_parquet_buffer_capacity(65_536), 65_536)
        with self.assertRaisesRegex(ValueError, "0, 512, 1024, 8192, 16384, 24576, 32768, 65536"):
            local_parquet_buffer_capacity(131_072)
        self.assertEqual(FIXED_CAPACITY, (8_192, 16_384, 24_576, 32_768, 65_536))


class DeltaSnapshotTests(unittest.TestCase):
    def test_replays_add_and_remove_actions_and_stages_exact_active_files(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "table"
            log = root / "_delta_log"
            log.mkdir(parents=True)
            schema = pa.schema([("id", pa.int64()), ("label", pa.string())])
            first = root / "old.parquet"
            active = root / "active.parquet"
            pq.write_table(pa.table({"id": [1], "label": ["old"]}, schema=schema), first)
            pq.write_table(pa.table({"id": [2, 3], "label": ["a", "b"]}, schema=schema), active)

            def add(path):
                stat = pq.read_metadata(root / path)
                return {"add": {"path": path, "size": (root / path).stat().st_size,
                                "stats": json.dumps({"numRecords": stat.num_rows})}}

            (log / "00000000000000000000.json").write_text(json.dumps(add("old.parquet")) + "\n")
            (log / "00000000000000000001.json").write_text(
                json.dumps({"remove": {"path": "old.parquet"}}) + "\n" + json.dumps(add("active.parquet")) + "\n"
            )

            snapshot = delta_snapshot(root)
            self.assertEqual(snapshot["version"], 1)
            self.assertEqual(snapshot["active_file_count"], 1)
            self.assertEqual(snapshot["active_rows_from_footers"], 2)
            self.assertEqual([f["path"] for f in snapshot["files"]], ["active.parquet"])
            self.assertEqual(read_schema(root, snapshot), [
                {"name": "id", "sql_type": "BIGINT"},
                {"name": "label", "sql_type": "VARCHAR"},
            ])
            staging = Path(tmp) / "staged" / "events"
            staged = stage_hardlinks(root, snapshot, staging)
            self.assertEqual(staged["hardlink_verified_count"], 1)
            self.assertEqual(staged["delta_logs_copied"], 2)
            self.assertEqual(staged["source_delta_log_manifest_sha256"], staged["staged_delta_log_manifest_sha256"])
            self.assertTrue((staging / "active.parquet").samefile(active))
            self.assertEqual(
                sorted(p.name for p in (staging / "_delta_log").glob("*.json")),
                ["00000000000000000000.json", "00000000000000000001.json"],
            )
            self.assertEqual(
                (staging / "_delta_log" / "00000000000000000001.json").read_bytes(),
                (log / "00000000000000000001.json").read_bytes(),
            )

    def test_rejects_path_escape(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "table"
            log = root / "_delta_log"
            log.mkdir(parents=True)
            (log / "00000000000000000000.json").write_text(
                json.dumps({"add": {"path": "../escape.parquet", "size": 0}}) + "\n"
            )
            with self.assertRaisesRegex(ValueError, "Unsafe Delta data path"):
                delta_snapshot(root)


class ResourceEvidenceTests(unittest.TestCase):
    def test_parses_cgroup_v2_and_v1_counters(self):
        v2 = parse_cgroup_snapshot(
            "@@FILE@@/sys/fs/cgroup/cpu.stat\nusage_usec 1250000\n"
            "@@FILE@@/sys/fs/cgroup/memory.current\n800\n"
            "@@FILE@@/sys/fs/cgroup/memory.peak\n1000\n"
        )
        self.assertEqual(v2["cpu_usage_seconds"], 1.25)
        self.assertEqual(v2["memory_current_bytes"], 800)
        self.assertEqual(v2["memory_peak_bytes"], 1000)

        v1 = parse_cgroup_snapshot(
            "@@FILE@@/sys/fs/cgroup/cpuacct.usage\n2250000000\n"
            "@@FILE@@/sys/fs/cgroup/memory/memory.usage_in_bytes\n900\n"
            "@@FILE@@/sys/fs/cgroup/memory/memory.max_usage_in_bytes\n1200\n"
        )
        self.assertEqual(v1["cpu_usage_seconds"], 2.25)
        self.assertEqual(v1["memory_current_bytes"], 900)
        self.assertEqual(v1["memory_peak_bytes"], 1200)

    def test_range_diagnostics_fail_closed_when_image_does_not_expose_counters(self):
        result = parquet_range_diagnostics({"scans": [{"files_opened": 1}]})
        self.assertEqual(result["status"], "missing")

    def test_range_diagnostics_require_enabled_untruncated_counters(self):
        scan = {
            "local_parquet_range_diagnostics_enabled": True,
            "local_parquet_ranges_truncated": False,
            "local_parquet_range_count": 2,
            "local_parquet_range_delivered_bytes": 13,
            "local_parquet_range_union_bytes": 8,
            "local_parquet_range_gap_count": 1,
            "local_parquet_range_gap_bytes": 5,
            "local_parquet_range_max_gap_bytes": 5,
            "local_parquet_range_gaps_le_4k": 1,
            "local_parquet_range_gaps_le_16k": 1,
            "local_parquet_range_gaps_le_64k": 1,
            "local_parquet_range_gaps_le_256k": 1,
            "local_parquet_range_gaps_le_1m": 1,
        }
        result = parquet_range_diagnostics({"scans": [scan]})
        self.assertEqual(result["status"], "complete")
        self.assertEqual(result["local_parquet_range_gap_bytes"], 5)
        scan["local_parquet_ranges_truncated"] = True
        self.assertEqual(parquet_range_diagnostics({"scans": [scan]})["status"], "truncated")

    def test_resource_delta_reports_cpu_and_memory_high_water(self):
        before = {
            "cpu_usage_seconds": 2.0, "memory_current_bytes": 200,
            "memory_peak_bytes": 500, "sampled_at_monotonic": 10.0,
        }
        after = {
            "cpu_usage_seconds": 5.0, "memory_current_bytes": 400,
            "memory_peak_bytes": 700, "sampled_at_monotonic": 12.0,
        }
        result = resource_delta(before, after, cpu_limit=4)
        self.assertEqual(result["cpu_usage_seconds"], 3.0)
        self.assertEqual(result["average_cpu_cores_used"], 1.5)
        self.assertEqual(result["cpu_percent_of_container_limit"], 37.5)
        self.assertEqual(result["memory_after_bytes"], 400)
        self.assertEqual(result["memory_peak_bytes"], 700)
        self.assertEqual(result["new_peak_bytes_during_interval"], 200)

    def test_atomic_progress_replaces_whole_json_file(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "report.json"
            atomic_write_json(path, {"state": "running", "query_results": []})
            atomic_write_json(path, {"state": "complete", "query_results": [{"id": "q1"}]})
            self.assertEqual(json.loads(path.read_text()), {"state": "complete", "query_results": [{"id": "q1"}]})
            self.assertEqual(list(Path(tmp).glob("*.tmp")), [])


if __name__ == "__main__":
    unittest.main()
