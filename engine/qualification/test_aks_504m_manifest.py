"""Unit coverage for the read-only 504M AKS source-manifest builder."""
from __future__ import annotations

import base64
from datetime import date
import hashlib
import json
from pathlib import Path
import tempfile
import unittest

import pyarrow as pa
import pyarrow.parquet as pq
from manifest_integrity import validate_manifest_payload

try:
    from . import aks_504m_manifest as manifest
except ImportError:
    import aks_504m_manifest as manifest


class Aks504mManifestTests(unittest.TestCase):
    def test_manifest_integrity_rejects_non_object_payloads(self):
        with self.assertRaisesRegex(ValueError, "must be a JSON object"):
            validate_manifest_payload([])

    def test_manifest_hashes_the_exact_snapshot_objects_and_expected_rows(self):
        with tempfile.TemporaryDirectory(prefix="kaveon-504m-manifest-") as temporary:
            root = Path(temporary)
            table = root / "table"
            (table / "_delta_log").mkdir(parents=True)
            parquet = table / "part-00000.parquet"
            batch = pa.table({
                "user_id": pa.array([10, 11, 10], type=pa.int64()),
                "actions": pa.array([2, 3, 5], type=pa.int64()),
                "event_date": pa.array([date(2026, 1, 1)] * 3, type=pa.date32()),
                "surface": pa.array(["Chat", "SQL", "Chat"], type=pa.string()),
            })
            pq.write_table(batch, parquet)
            delta_log = table / "_delta_log" / "00000000000000000000.json"
            delta_log.write_text(json.dumps({"add": {
                "path": parquet.name,
                "size": parquet.stat().st_size,
                "stats": json.dumps({"numRecords": 3}),
            }}) + "\n", encoding="utf-8")

            result = manifest.build_manifest(
                delta_table=table,
                data_root=root,
                account="exampleaccount",
                container="lake",
                prefix="snapshots/run-1",
                table_location="events",
                query_ids=["count_star"],
                expected_rows=3,
            )

            dataset = result["dataset"]
            self.assertEqual(dataset["rows"], 3)
            self.assertEqual(dataset["active_file_count"], 1)
            self.assertEqual(dataset["table"]["format"], "Delta")
            self.assertEqual(dataset["table"]["schema"], "usage")
            self.assertEqual(dataset["table"]["columns"][0]["data_type"], "Int64")
            objects = {item["path"]: item for item in dataset["objects"]}
            self.assertEqual(set(objects), {
                "snapshots/run-1/events/_delta_log/00000000000000000000.json",
                "snapshots/run-1/events/part-00000.parquet",
            })
            self.assertEqual(objects["snapshots/run-1/events/part-00000.parquet"]["bytes"], parquet.stat().st_size)
            self.assertEqual(result["query_corpus"]["queries"]["count_star"]["result_rows"], 1)
            self.assertEqual(
                result["query_corpus"]["queries"]["count_star"]["result_sha256"],
                hashlib.sha256(b"[[3]]").hexdigest(),
            )
            unsigned = dict(result)
            payload_hash = unsigned.pop("manifest_payload_sha256")
            encoded = json.dumps(unsigned, indent=2).encode("utf-8") + b"\n"
            self.assertEqual(payload_hash, hashlib.sha256(encoded).hexdigest())
            self.assertEqual(validate_manifest_payload(result), payload_hash)
            tampered = dict(result)
            tampered["dataset"] = dict(dataset, rows=4)
            with self.assertRaisesRegex(ValueError, "does not match"):
                validate_manifest_payload(tampered)

    def test_paths_and_types_fail_closed(self):
        for value in ("", ".", "../escape", "/absolute"):
            with self.subTest(value=value), self.assertRaises(ValueError):
                manifest.safe_relative(value, "path")
        with self.assertRaisesRegex(ValueError, "Unsupported 504M catalog type"):
            manifest.kaveon_type("TIMESTAMP")

    def test_unknown_and_duplicate_query_ids_are_rejected(self):
        with self.assertRaisesRegex(ValueError, "Unknown 504M query IDs"):
            manifest.selected_queries(["not-a-query"], manifest.DEFAULT_FIXTURE)
        with self.assertRaisesRegex(ValueError, "must be unique"):
            manifest.selected_queries(["count_star", "count_star"], manifest.DEFAULT_FIXTURE)


if __name__ == "__main__":
    unittest.main()
