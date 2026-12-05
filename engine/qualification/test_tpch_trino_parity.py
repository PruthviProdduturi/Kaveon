"""Focused tests for the local TPC-H result/schema differential harness."""
from pathlib import Path
import json
import sys
import tempfile
import unittest
import argparse
from trino.exceptions import HttpError

sys.path.insert(0, str(Path(__file__).parent))

import tpch_trino_parity as parity
import tpch_local_differential as local


class TpchTrinoParityTests(unittest.TestCase):
    def test_approximate_result_detection_uses_output_sql_types(self):
        self.assertTrue(parity.result_has_approximate_numeric({
            "columns": [{"name": "total", "type": "double"}], "rows": [[1.0]],
        }))
        self.assertTrue(parity.result_has_approximate_numeric({
            "columns": [{"name": "ratio", "type": "real"}], "rows": [[1.0]],
        }))
        self.assertFalse(parity.result_has_approximate_numeric({
            "columns": [{"name": "total", "type": "decimal(38, 2)"}], "rows": [[1]],
        }))
        self.assertFalse(parity.result_has_approximate_numeric({"error": {"name": "error"}}))

    def test_repeatability_fingerprints_detect_value_drift_without_storing_rows(self):
        stable = parity.repeatability_fingerprints([
            {"columns": [{"type": "double"}], "rows": [[2.0]]},
            {"columns": [{"type": "double"}], "rows": [[2.0]]},
        ])
        unstable = parity.repeatability_fingerprints([
            {"columns": [{"type": "double"}], "rows": [[2.0]]},
            {"columns": [{"type": "double"}], "rows": [[2.0000000000000004]]},
        ])
        self.assertTrue(stable["stable"])
        self.assertEqual(len(stable["sha256"]), 2)
        self.assertFalse(unstable["stable"])

    def test_canonical_file_loads_all_22_read_only_queries_in_order(self):
        cases = parity.load_queries()
        self.assertEqual([case["name"] for case in cases], [f"Q{i}" for i in range(1, 23)])
        self.assertTrue(all(case["sql"].upper().startswith("SELECT") for case in cases))
        self.assertTrue(all(not case["sql"].endswith(";") for case in cases))

    def test_query_loader_fails_closed_on_missing_duplicate_or_multiple_statement(self):
        for sql in (
            "-- Q1\nSELECT 1;\n",
            "-- Q1\nSELECT 1; SELECT 2;\n",
            "-- Q1\nSELECT 1;\n" + "\n".join(f"-- Q{i}\nSELECT {i};" for i in range(1, 22)),
        ):
            with tempfile.TemporaryDirectory() as directory:
                path = Path(directory) / "queries.sql"
                path.write_text(sql, encoding="utf-8")
                with self.assertRaises(ValueError):
                    parity.load_queries(path)

    def test_order_detection_ignores_nested_order_by_and_quoted_text(self):
        self.assertFalse(parity._has_top_level_order_by(
            "SELECT * FROM (SELECT x FROM t ORDER BY x) q"
        ))
        self.assertFalse(parity._has_top_level_order_by("SELECT 'ORDER BY x' AS x"))
        self.assertTrue(parity._has_top_level_order_by(
            "SELECT * FROM (SELECT x FROM t ORDER BY x) q ORDER BY x"
        ))

    def test_loopback_only_endpoint_gate_rejects_cloud_addresses(self):
        self.assertEqual(parity.local_endpoint("http://127.0.0.1:8080").hostname, "127.0.0.1")
        with self.assertRaises(argparse.ArgumentTypeError):
            parity.local_endpoint("https://kaveon.example")

    def test_export_aliases_preserve_the_canonical_tpch_table_contract(self):
        fixture = Path(__file__).parent / "fixtures" / "tpch" / "tables.json"
        contract = json.loads(fixture.read_text(encoding="utf-8"))
        expected = {table["name"]: [column[0] for column in table["columns"]]
                    for table in contract["tables"]}
        self.assertEqual(set(local.TPCH_COLUMNS), set(local.TABLES))
        for table in local.TABLES:
            with self.subTest(table=table):
                target_names = [target for _source, target in local.TPCH_COLUMNS[table]]
                self.assertEqual(target_names, expected[table])
                self.assertEqual(len(target_names), len(set(target_names)))

    def test_order_semantics_match_canonical_unordered_queries(self):
        cases = {case["name"]: case for case in parity.load_queries()}
        unordered = {6, 14, 17, 19}
        for number in unordered:
            self.assertFalse(parity._has_top_level_order_by(cases[f"Q{number}"]["sql"]))
        self.assertTrue(all(parity._has_top_level_order_by(cases[f"Q{i}"]["sql"])
                            for i in range(1, 23) if i not in unordered))

    def test_query_selector_defaults_to_all_and_writes_requested_cases_in_canonical_order(self):
        self.assertEqual(len(local.select_queries(None)), 22)
        selected = local.select_queries(["Q21", "Q2"])
        self.assertEqual([case["name"] for case in selected], ["Q2", "Q21"])
        with tempfile.TemporaryDirectory() as directory:
            query_file = local.write_query_file(Path(directory), ["Q21", "Q2"])
            loaded = parity.load_queries(query_file, require_all=False)
            self.assertEqual(loaded, selected)

    def test_query_selector_rejects_unknown_and_duplicate_ids(self):
        with self.assertRaisesRegex(ValueError, "Q23"):
            local.select_queries(["Q23"])
        with self.assertRaisesRegex(ValueError, "only once"):
            local.select_queries(["Q2", "Q2"])

    def test_http_error_report_preserves_bounded_safe_body_identity(self):
        body = json.dumps({
            "error": {
                "errorName": "TASK_RESULT_NOT_RETAINED",
                "message": "streamed result was not retained",
                "access_token": "secret-token-value",
            },
            "queryId": "query_20261128_123456_00001_abcd",
            "authorization": "Bearer secret-header-value",
        }).encode("utf-8")
        details = parity.client_http_error_details(
            HttpError(f"error 409: {body!r}")
        )

        self.assertEqual(details["status"], 409)
        self.assertEqual(details["error_name"], "TASK_RESULT_NOT_RETAINED")
        self.assertEqual(details["query_id"], "query_20261128_123456_00001_abcd")
        self.assertIn("streamed result was not retained", details["response_body"])
        self.assertLessEqual(
            len(details["response_body"]), parity.MAX_HTTP_ERROR_BODY_CHARS
        )
        self.assertNotIn("secret-token-value", details["response_body"])
        self.assertNotIn("secret-header-value", details["response_body"])

    def test_http_error_report_bounds_and_redacts_non_json_body(self):
        details = parity.client_http_error_details(
            HttpError("error 409: b'authorization=Bearer secret-value " + "x" * 5000 + "'")
        )
        self.assertEqual(details["status"], 409)
        self.assertLessEqual(
            len(details["response_body"]), parity.MAX_HTTP_ERROR_BODY_CHARS
        )
        self.assertNotIn("secret-value", details["response_body"])

    def test_query_diagnostics_keep_bounded_redacted_engine_failure(self):
        summary = parity.summarize_kaveon_query_record({
            "state": "FAILED",
            "error": "execution failed: authorization=Bearer secret-value " + "x" * 600,
            "error_code": "DISTRIBUTED_EXECUTION_ERROR",
            "timings": {"planning_us": 17, "planning_phases": {"binding_us": 3}},
        }, "query-1")
        self.assertEqual(summary["query_id"], "query-1")
        self.assertEqual(summary["error_code"], "DISTRIBUTED_EXECUTION_ERROR")
        self.assertLessEqual(len(summary["error"]), 512)
        self.assertIn("[REDACTED]", summary["error"])
        self.assertNotIn("secret-value", summary["error"])

    def test_describe_types_are_mapped_to_explicit_kaveon_table_ddl(self):
        describe_rows = [
            ("orderkey", "bigint", "", ""),
            ("partkey", "bigint", "", ""),
            ("suppkey", "bigint", "", ""),
            ("linenumber", "integer", "", ""),
            ("quantity", "double", "", ""),
            ("extendedprice", "double", "", ""),
            ("discount", "double", "", ""),
            ("tax", "double", "", ""),
            ("returnflag", "varchar(1)", "", ""),
            ("linestatus", "varchar(1)", "", ""),
            ("shipdate", "date", "", ""),
            ("commitdate", "date", "", ""),
            ("receiptdate", "date", "", ""),
            ("shipinstruct", "varchar(25)", "", ""),
            ("shipmode", "varchar(10)", "", ""),
            ("comment", "varchar(44)", "", ""),
        ]
        columns = local.logical_columns_from_describe("lineitem", describe_rows)
        drop, create = local.create_table_sql("lineitem", columns)
        self.assertEqual(drop, "DROP TABLE IF EXISTS kaveon.default.lineitem")
        self.assertIn('"l_returnflag" varchar(1)', create)
        self.assertIn('"l_shipinstruct" varchar(25)', create)
        self.assertIn('"l_quantity" double', create)
        self.assertIn("WITH (location = 'lineitem', format = 'parquet')", create)

    def test_describe_mapping_fails_when_source_schema_is_incomplete(self):
        with self.assertRaisesRegex(ValueError, "omitted columns"):
            local.logical_columns_from_describe("region", [("regionkey", "bigint")])


if __name__ == "__main__":
    unittest.main()
