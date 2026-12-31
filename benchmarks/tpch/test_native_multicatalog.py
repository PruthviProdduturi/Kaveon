"""Unit checks for mixed Parquet/Delta native-catalog fixtures."""

import json
import hashlib
from pathlib import Path
import tempfile
import unittest

from benchmarks.tpch import native_multicatalog as federation


class NativeMulticatalogFixtureTests(unittest.TestCase):
    def test_delta_log_wraps_each_existing_file_without_rewriting_data(self):
        with tempfile.TemporaryDirectory() as temporary:
            table = Path(temporary)
            first = table / "part-00000.parquet"
            second = table / "part-00001.parquet"
            first.write_bytes(b"fixture-one")
            second.write_bytes(b"fixture-two")
            hashes = [hashlib.sha256(path.read_bytes()).hexdigest() for path in (first, second)]
            columns = [
                {"name": "id", "type": "bigint"},
                {"name": "label", "type": "varchar(25)"},
                {"name": "amount", "type": "double"},
            ]

            digest = federation.write_delta_log(table, columns)

            self.assertEqual(
                hashes,
                [hashlib.sha256(path.read_bytes()).hexdigest() for path in (first, second)],
            )
            commit_path = table / "_delta_log" / "00000000000000000000.json"
            self.assertEqual(digest, hashlib.sha256(commit_path.read_bytes()).hexdigest())
            actions = [json.loads(line) for line in commit_path.read_text(encoding="utf-8").splitlines()]
            self.assertEqual(actions[0], {"protocol": {"minReaderVersion": 1, "minWriterVersion": 2}})
            schema = json.loads(actions[1]["metaData"]["schemaString"])
            self.assertEqual([field["type"] for field in schema["fields"]], ["long", "string", "double"])
            self.assertEqual([action["add"]["path"] for action in actions[2:]],
                             ["part-00000.parquet", "part-00001.parquet"])

    def test_delta_fixture_refuses_unqualified_types_and_formats(self):
        with tempfile.TemporaryDirectory() as temporary:
            table = Path(temporary)
            (table / "part.parquet").write_bytes(b"fixture")
            with self.assertRaisesRegex(ValueError, "type is not qualified"):
                federation.write_delta_log(table, [{"name": "id", "type": "decimal(10,2)"}])

        with self.assertRaisesRegex(ValueError, "Unsupported native catalog format"):
            federation.table_ddl("lake", "schema", "table", [], "table", "iceberg")

    def test_native_catalog_ddl_can_declare_delta_format(self):
        sql = federation.table_ddl(
            "sourceb", "crm", "customer", [{"name": "id", "type": "bigint"}],
            "customer", "delta",
        )
        self.assertIn("format = 'delta'", sql)


if __name__ == "__main__":
    unittest.main()
