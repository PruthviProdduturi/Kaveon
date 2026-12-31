import math
import unittest
from unittest import mock

from same_files import (
    EXTENDED_QUERIES,
    QUERIES,
    bounded_plan_record,
    bounded_query_telemetry,
    bootstrap_kaveon_fixture,
    capture_kaveon_plan,
    capture_trino_plan,
    correctness_preflight_order,
    distributed_node_budget,
    execute_kaveon_paged,
    failed_plan_record,
    local_hash_join_runtime_filter_env,
    normalize_result_schema,
    performance_gates,
    rows_match,
    rows_match_exact,
    result_schemas_match,
    RUNTIME_FILTER_JOIN_QUERIES,
    runtime_filter_join_fixture_spec,
    select_queries,
    trino_result_schema,
    validated_trino_next_uri,
)


class FakeResponse:
    def __init__(self, payload, *, status=200):
        self.payload = payload
        self.status_code = status
        self.ok = status < 400

    def json(self):
        return self.payload

    def raise_for_status(self):
        if not self.ok:
            raise RuntimeError(f"HTTP {self.status_code}")


class SameFilesPagedQueryTests(unittest.TestCase):
    def test_fixture_bootstrap_registers_local_catalog_and_releases_setup_statements(self):
        calls = []

        class Session:
            def post(self, url, **kwargs):
                calls.append(("POST", url, kwargs["json"]["query"]))
                return FakeResponse({"id": f"setup-{len(calls)}", "state": "FINISHED"})

            def delete(self, url, **_kwargs):
                calls.append(("DELETE", url))
                return FakeResponse({})

        bootstrap_kaveon_fixture(Session(), "http://engine", {"Authorization": "Bearer test"})
        statements = [call[2] for call in calls if call[0] == "POST"]
        self.assertEqual(len(statements), 4)
        self.assertIn("base_path = '/data'", statements[0])
        self.assertIn("Kaveon.default.events", statements[2])
        self.assertIn("location = 'customers'", statements[3])
        self.assertEqual(sum(call[0] == "DELETE" for call in calls), 4)

    def test_trino_result_uri_stays_on_origin_and_belongs_to_statement(self):
        self.assertEqual(
            validated_trino_next_uri(
                "http://127.0.0.1:8080", "q1", "/v1/trino/query/q1/results/2",
            ),
            "http://127.0.0.1:8080/v1/trino/query/q1/results/2",
        )
        for next_uri in (
            "http://attacker.invalid/v1/trino/query/q1/results/2",
            "/v1/trino/query/q2/results/2",
            "/v1/trino/query/q1/results/not-a-page",
            "/v1/trino/query/q1/results/2?token=leak",
        ):
            with self.subTest(next_uri=next_uri), self.assertRaises(AssertionError):
                validated_trino_next_uri("http://127.0.0.1:8080", "q1", next_uri)

    def test_result_schema_is_exact_for_required_trino_fields(self):
        columns = [{
            "name": "total",
            "type": "bigint",
            "typeSignature": {"rawType": "bigint", "arguments": []},
        }]
        self.assertTrue(result_schemas_match(columns, [dict(columns[0])]))
        self.assertFalse(result_schemas_match(
            columns,
            columns + [{"name": "extra", "type": "bigint", "typeSignature": {"rawType": "bigint", "arguments": []}}],
        ))
        self.assertFalse(result_schemas_match(
            columns,
            [{**columns[0], "name": "renamed"}],
        ))
        self.assertFalse(result_schemas_match(
            columns,
            [{**columns[0], "type": "integer", "typeSignature": {"rawType": "integer", "arguments": []}}],
        ))
        self.assertFalse(result_schemas_match(
            columns,
            [{**columns[0], "typeSignature": {"rawType": "bigint", "arguments": [{"kind": "LONG", "value": 1}]}}],
        ))

    def test_result_schema_validation_fails_closed_on_missing_metadata(self):
        for columns in (None, {}, [{}], [{"name": "x", "type": "bigint"}],
                        [{"name": "x", "typeSignature": {"rawType": "bigint"}}],
                        [{"name": "x", "type": "bigint", "typeSignature": None}],
                        [{"name": "x", "type": "bigint", "typeSignature": {"arguments": []}}],
                        [{"name": "x", "type": "bigint", "typeSignature": {"rawType": "bigint"}}],
                        [{"name": "x", "type": "bigint", "typeSignature": {"rawType": "bigint", "arguments": []}, "nullable": True}]):
            with self.subTest(columns=columns), self.assertRaises(AssertionError):
                normalize_result_schema(columns)

    def test_trino_result_schema_requires_structured_query_columns(self):
        class Cursor:
            _query = type("Query", (), {"columns": [{
                "name": "x", "type": "integer", "typeSignature": {"rawType": "integer", "arguments": []},
            }]})()

        self.assertEqual(trino_result_schema(Cursor()), [{
            "name": "x", "type": "integer", "typeSignature": {"rawType": "integer", "arguments": []},
        }])
        with self.assertRaises(AssertionError):
            trino_result_schema(object())

    def test_extended_suite_contains_selective_join_probe_case(self):
        sql = EXTENDED_QUERIES["selective_join"]

        self.assertIn("JOIN customers c ON e.customer_id=c.customer_id", sql)
        self.assertIn("WHERE c.customer_id < 1000", sql)
        self.assertIn("COUNT(*)", sql)
        self.assertIn("SUM(e.amount)", sql)

    def test_runtime_filter_fixture_is_sorted_sparse_and_has_no_static_join_key_filter(self):
        spec = runtime_filter_join_fixture_spec(10_000, 100)
        self.assertEqual(spec["events_per_customer_max"], 100)
        self.assertEqual(spec["selected_dimension_keys"], 1)
        self.assertIn("FLOOR(i / 100)", spec["fact_sql"])
        self.assertIn("i % 997 = 0", spec["dimension_sql"])

        generated_customer_ids = [event_id // 100 for event_id in range(10_000)]
        self.assertEqual(generated_customer_ids, sorted(generated_customer_ids))
        self.assertTrue(all(event_id >= customer_id for event_id, customer_id in enumerate(generated_customer_ids)))

        sql = RUNTIME_FILTER_JOIN_QUERIES["runtime_filter_join"]
        self.assertIn("ON e.customer_id=c.customer_id", sql)
        self.assertIn("WHERE c.segment=1", sql)
        self.assertNotIn("customer_id <", sql)
        self.assertNotIn("customer_id IN", sql)

    def test_runtime_filter_join_is_opt_in_and_pair_selects_only_experiment_query(self):
        self.assertNotIn("runtime_filter_join", select_queries("extended"))
        self.assertEqual(
            select_queries("extended", "runtime_filter_join_pair", include_runtime_filter_join=True),
            RUNTIME_FILTER_JOIN_QUERIES,
        )
        self.assertEqual(
            select_queries("extended", "runtime_filter_join", include_runtime_filter_join=True),
            {"runtime_filter_join": RUNTIME_FILTER_JOIN_QUERIES["runtime_filter_join"]},
        )

    def test_local_hash_join_runtime_filter_switch_defaults_on_and_can_turn_off(self):
        self.assertEqual(local_hash_join_runtime_filter_env(), "true")
        self.assertEqual(local_hash_join_runtime_filter_env("on"), "true")
        self.assertEqual(local_hash_join_runtime_filter_env("off"), "false")
        with self.assertRaisesRegex(ValueError, "must be 'on' or 'off'"):
            local_hash_join_runtime_filter_env("sometimes")

    def test_query_id_selects_one_case_without_changing_default_suites(self):
        self.assertEqual(select_queries("diagnostic"), QUERIES)
        self.assertEqual(select_queries("extended"), EXTENDED_QUERIES)
        self.assertEqual(
            select_queries("extended", "selective_join"),
            {"selective_join": EXTENDED_QUERIES["selective_join"]},
        )

    def test_query_id_refuses_unknown_or_out_of_suite_case(self):
        with self.assertRaisesRegex(ValueError, "Unknown query id.*not_a_query"):
            select_queries("extended", "not_a_query")
        with self.assertRaisesRegex(ValueError, "Unknown query id.*selective_join"):
            select_queries("diagnostic", "selective_join")

    def test_query_id_can_select_opt_in_local_parquet_scan_case(self):
        self.assertEqual(
            select_queries(
                "extended", "local_parquet_scan", include_local_parquet_scan=True,
            ),
            {"local_parquet_scan": "SELECT COUNT(*), SUM(amount) FROM events_parquet WHERE amount > 500"},
        )

    def test_single_query_selection_cannot_pass_full_suite_publication_gate(self):
        common = {
            "docker_image": "kaveon-engine:qualification",
            "workers": 0,
            "suite": "extended",
            "rows": 5_000_000,
            "customers": 100_000,
            "warmups": 5,
            "repetitions": 30,
        }
        self.assertTrue(performance_gates(**common)["publication_workload_gate"])
        self.assertFalse(
            performance_gates(**common, query_id="selective_join")["publication_workload_gate"]
        )

    def test_distributed_comparison_splits_the_reference_resource_budget(self):
        budgets = distributed_node_budget(2)
        self.assertEqual(len(budgets), 3)
        self.assertLessEqual(abs(sum(node["nano_cpus"] for node in budgets) - 4_000_000_000), 3_000)
        self.assertEqual(sum(node["memory_bytes"] for node in budgets), 8 * 1024**3)

        gate = performance_gates(
            docker_image="kaveon-engine:qualification", workers=2, suite="extended",
            rows=5_000_000, customers=100_000, warmups=1, repetitions=3,
        )
        self.assertTrue(gate["fair_performance_comparison"])
        self.assertIn("aggregate budget", gate["limitation"])

        native_gate = performance_gates(
            docker_image=None, workers=2, suite="extended", rows=5_000_000,
            customers=100_000, warmups=1, repetitions=3,
        )
        self.assertFalse(native_gate["fair_performance_comparison"])

    def test_direct_engine_comparison_rejects_one_ulp_float_difference(self):
        reference = 1.0
        adjacent = math.nextafter(reference, math.inf)

        self.assertFalse(rows_match_exact([[reference]], [[adjacent]]))
        self.assertTrue(rows_match_exact([[reference]], [[reference]]))
        self.assertTrue(rows_match_exact([[float("nan")]], [[float("nan")]]))
        self.assertFalse(rows_match_exact([[True]], [[1]]))
        self.assertFalse(rows_match_exact([[1]], [[1.0]]))
        # The DuckDB reference comparator remains deliberately tolerant; the
        # direct Trino comparison must be the stricter acceptance gate.
        self.assertTrue(rows_match([[reference]], [[adjacent]]))

    def test_correctness_preflight_alternates_engine_order(self):
        self.assertEqual(correctness_preflight_order(0), ("trino", "kaveon"))
        self.assertEqual(correctness_preflight_order(1), ("kaveon", "trino"))
        self.assertEqual(correctness_preflight_order(2), ("trino", "kaveon"))

    def test_history_and_result_release_are_excluded_from_query_latency(self):
        calls = []

        class Session:
            def post(self, url, **kwargs):
                calls.append(("POST", url))
                self.asserted = kwargs
                return FakeResponse({
                    "id": "q1", "stats": {"state": "RUNNING"}, "data": [[1]],
                    "columns": [{"name": "x", "type": "bigint",
                                 "typeSignature": {"rawType": "bigint", "arguments": []}}],
                    "nextUri": "http://engine/v1/trino/query/q1/results/0",
                })

            def get(self, url, **kwargs):
                calls.append(("GET", url))
                if url == "http://engine/v1/trino/query/q1/results/0":
                    return FakeResponse({
                        "id": "q1", "stats": {"state": "FINISHED"},
                        "columns": [{"name": "x", "type": "bigint",
                                     "typeSignature": {"rawType": "bigint", "arguments": []}}],
                        "data": [[2]], "nextUri": None,
                    })
                if url == "http://engine/v1/query/q1":
                    return FakeResponse({
                        "execution": {"mode": "distributed"},
                        "timings": {"planning_us": 11, "execution_us": 22,
                                    "result_serialization_us": 33},
                        "stages": [{"stage_id": 0, "state": "FINISHED", "elapsed_us": 44,
                                    "tasks": [{"task_id": "t1", "elapsed_us": 40}]}],
                    })
                raise AssertionError(f"unexpected GET {url}")

            def delete(self, url, **kwargs):
                calls.append(("DELETE", url))
                return FakeResponse({})

        # Query+page = 1s, history inspection is paused, release = 1s.
        session = Session()
        with mock.patch("same_files.time.perf_counter", side_effect=[0.0, 1.0, 5.0, 6.0]):
            rows, elapsed_ms, telemetry, release_ms, result_pages = execute_kaveon_paged(
                session, "http://engine", {
                    "X-Trino-Catalog": "Kaveon", "X-Trino-Schema": "default",
                    "X-Trino-Session": "result_cache=false",
                }, "SELECT 1", capture_telemetry=True,
            )

        self.assertEqual(rows, [[1], [2]])
        self.assertEqual(elapsed_ms, 1000.0)
        self.assertEqual(release_ms, 1000.0)
        self.assertEqual(result_pages, 1)
        self.assertEqual(telemetry["planning_us"], 11)
        self.assertEqual(telemetry["execution_us"], 22)
        self.assertEqual(telemetry["result_serialization_us"], 33)
        self.assertEqual(telemetry["execution_mode"], "distributed")
        self.assertEqual(telemetry["stage_count"], 1)
        self.assertEqual(telemetry["tasks"][0]["task_id"], "t1")
        self.assertEqual(session.asserted["data"], "SELECT 1")
        self.assertEqual(session.asserted["headers"]["Content-Type"], "text/plain; charset=utf-8")
        self.assertEqual(session.asserted["headers"]["X-Trino-Session"], "result_cache=false")
        self.assertEqual(calls, [
            ("POST", "http://engine/v1/trino/statement"),
            ("GET", "http://engine/v1/trino/query/q1/results/0"),
            ("GET", "http://engine/v1/query/q1"),
            ("DELETE", "http://engine/v1/query/q1"),
        ])

    def test_paged_kaveon_preflight_captures_and_validates_schema(self):
        schema = [{"name": "x", "type": "bigint", "typeSignature": {"rawType": "bigint", "arguments": []}}]

        class Session:
            def __init__(self, columns):
                self.columns = columns
                self.deleted = False

            def post(self, _url, **_kwargs):
                return FakeResponse({"id": "q-schema", "stats": {"state": "FINISHED"}, "data": [[1]],
                                     "columns": self.columns, "nextUri": None})

            def delete(self, _url, **_kwargs):
                self.deleted = True
                return FakeResponse({})

        session = Session(schema)
        rows, _elapsed, _telemetry, columns, _release_ms, _pages = execute_kaveon_paged(
            session, "http://engine", {}, "SELECT 1", capture_columns=True,
        )
        self.assertEqual(rows, [[1]])
        self.assertEqual(normalize_result_schema(columns), normalize_result_schema(schema))
        self.assertTrue(session.deleted)

        missing = Session(None)
        with self.assertRaisesRegex(AssertionError, "schema metadata is missing"):
            execute_kaveon_paged(
                missing, "http://engine", {}, "SELECT 1", capture_columns=True,
            )
        self.assertTrue(missing.deleted)

    def test_page_failure_still_releases_query_state(self):
        calls = []

        class Session:
            def post(self, url, **kwargs):
                calls.append(("POST", url))
                return FakeResponse({"id": "q2", "stats": {"state": "RUNNING"}, "data": [],
                                     "nextUri": "/v1/trino/query/q2/results/0"})

            def get(self, url, **kwargs):
                calls.append(("GET", url))
                raise RuntimeError("page read failed")

            def delete(self, url, **kwargs):
                calls.append(("DELETE", url))
                return FakeResponse({})

        with self.assertRaisesRegex(RuntimeError, "page read failed"):
            execute_kaveon_paged(Session(), "http://engine", {}, "SELECT 1")

        self.assertEqual(calls, [
            ("POST", "http://engine/v1/trino/statement"),
            ("GET", "http://engine/v1/trino/query/q2/results/0"),
            ("DELETE", "http://engine/v1/query/q2"),
        ])

    def test_history_failure_is_recorded_but_query_is_still_released(self):
        calls = []

        class Session:
            def post(self, url, **kwargs):
                calls.append(("POST", url))
                return FakeResponse({"id": "q3", "stats": {"state": "FINISHED"}, "data": [[3]],
                                     "nextUri": None})

            def get(self, url, **kwargs):
                calls.append(("GET", url))
                raise RuntimeError("history unavailable")

            def delete(self, url, **kwargs):
                calls.append(("DELETE", url))
                return FakeResponse({})

        with mock.patch("same_files.time.perf_counter", side_effect=[1.0, 2.0, 4.0, 4.5]):
            rows, elapsed_ms, telemetry, release_ms, pages = execute_kaveon_paged(
                Session(), "http://engine", {}, "SELECT 3", capture_telemetry=True,
            )

        self.assertEqual(rows, [[3]])
        self.assertEqual(elapsed_ms, 1000.0)
        self.assertEqual(release_ms, 500.0)
        self.assertEqual(pages, 0)
        self.assertEqual(telemetry["error"], "history unavailable")
        self.assertEqual(calls[-1], ("DELETE", "http://engine/v1/query/q3"))


class BoundedQueryTelemetryTests(unittest.TestCase):
    def test_preserves_query_and_task_scan_counters_without_unbounded_fields(self):
        summary = bounded_query_telemetry({
            "execution": {"mode": "distributed", "detail": "partitioned join and aggregate"},
            "scans": [
                {"files_opened": 5, "compressed_bytes_read": 1234, "read_ns": 99,
                 "parquet_next_calls": 12, "parquet_next_ns": 88,
                 "parquet_next_cpu_ns": 66,
                 "late_filter_batches": 2,
                 "late_filter_predicate_cpu_ns": 17,
                 "late_filter_materialize_cpu_ns": 19,
                 "decoder_filter_batches": 3,
                 "decoder_filter_predicate_cpu_ns": 23,
                 "local_file_read_calls": 24, "local_file_read_ns": 55,
                 "local_file_read_cpu_ns": 11,
                 "local_file_range_reads": 0, "local_file_range_read_ns": 0,
                 "local_file_read_size_buckets": [{"lower_bytes_inclusive": 0,
                                               "upper_bytes_exclusive": 1024,
                                               "calls": 24}],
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
                 "local_parquet_range_diagnostics_enabled": True,
                 "local_parquet_ranges_truncated": False,
                 "parquet_next_residual_ns": 33,
                 "unexpected_large_payload": "x" * 100_000},
            ],
            "stages": [{"stage_id": 2, "tasks": [{
                "task_id": "task-1",
                "execution": {"exchange_input_bytes": 500, "spill_bytes_written": 0},
                "scan": {"row_groups_selected": 7, "local_bytes_read": 4321,
                         "unexpected_large_payload": "x" * 100_000},
            }]}],
        })

        self.assertEqual(summary["execution_mode"], "distributed")
        self.assertEqual(summary["execution_detail"], "partitioned join and aggregate")
        self.assertEqual(summary["scans"], [{
            "files_opened": 5, "compressed_bytes_read": 1234, "read_ns": 99,
            "parquet_next_calls": 12, "parquet_next_ns": 88,
            "parquet_next_cpu_ns": 66,
            "late_filter_batches": 2,
            "late_filter_predicate_cpu_ns": 17,
            "late_filter_materialize_cpu_ns": 19,
            "decoder_filter_batches": 3,
            "decoder_filter_predicate_cpu_ns": 23,
            "local_file_read_calls": 24, "local_file_read_ns": 55,
            "local_file_read_cpu_ns": 11,
            "local_file_range_reads": 0, "local_file_range_read_ns": 0,
            "local_file_read_size_buckets": [{"lower_bytes_inclusive": 0,
                                          "upper_bytes_exclusive": 1024,
                                          "calls": 24}],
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
            "local_parquet_range_diagnostics_enabled": True,
            "local_parquet_ranges_truncated": False,
            "parquet_next_residual_ns": 33,
        }])
        self.assertEqual(summary["scan_count"], 1)
        task = summary["tasks"][0]
        self.assertEqual(task["execution"]["exchange_input_bytes"], 500)
        self.assertEqual(task["scan"], {"row_groups_selected": 7, "local_bytes_read": 4321})

    def test_caps_query_scans_tasks_and_stages(self):
        summary = bounded_query_telemetry({
            "scans": [{"files_opened": index} for index in range(3)],
            "stages": [{
                "stage_id": index,
                "tasks": [{"task_id": f"{index}-{task}"} for task in range(3)],
            } for index in range(3)],
        }, max_stages=2, max_tasks=2, max_scans=1)

        self.assertEqual(summary["stage_count"], 3)
        self.assertEqual(len(summary["stages"]), 2)
        self.assertEqual(summary["stages_truncated"], 1)
        self.assertEqual(summary["task_count"], 9)
        self.assertEqual(len(summary["tasks"]), 2)
        self.assertEqual(summary["tasks_truncated"], 7)
        self.assertEqual(summary["scan_count"], 3)
        self.assertEqual(summary["scans"], [{"files_opened": 0}])
        self.assertEqual(summary["scans_truncated"], 2)


class BoundedPlanCaptureTests(unittest.TestCase):
    def test_hash_covers_full_plan_while_excerpt_is_capped(self):
        rows = [["fragment 1"], ["operator"], ["x" * 20]]
        record = bounded_plan_record(rows, engine="trino", statement="EXPLAIN SELECT 1", max_chars=12)

        self.assertEqual(record["excerpt"], "fragment 1\no")
        self.assertTrue(record["excerpt_truncated"])
        self.assertEqual(record["plan_rows"], 3)
        self.assertEqual(record["plan_characters"], len("fragment 1\noperator\n" + "x" * 20))
        self.assertEqual(
            record["plan_sha256"],
            __import__("hashlib").sha256(("fragment 1\noperator\n" + "x" * 20).encode()).hexdigest(),
        )

    def test_hash_is_stable_and_rows_are_normalized(self):
        first = bounded_plan_record([["a", None], [2]], engine="kaveon", statement="EXPLAIN SELECT 1")
        second = bounded_plan_record([["a", None], [2]], engine="kaveon", statement="EXPLAIN SELECT 1")

        self.assertEqual(first["plan_sha256"], second["plan_sha256"])
        self.assertEqual(first["excerpt"], "a\tNULL\n2")
        self.assertFalse(first["excerpt_truncated"])

    def test_trino_capture_runs_distributed_explain_and_caps_output(self):
        class Cursor:
            statement = None

            def execute(self, statement):
                self.statement = statement
                return self

            def fetchall(self):
                return [["plan" * 10]]

        cursor = Cursor()
        plan = capture_trino_plan(cursor, "SELECT 1", max_chars=8)

        self.assertEqual(cursor.statement, "EXPLAIN (TYPE DISTRIBUTED) SELECT 1")
        self.assertEqual(plan["excerpt"], "planplan")
        self.assertTrue(plan["excerpt_truncated"])
        self.assertEqual(plan["engine"], "trino")

    def test_kaveon_capture_uses_same_distributed_explain_sql_outside_timing_helper(self):
        with mock.patch("same_files.execute_kaveon_paged", return_value=([["kaveon plan"]], 123, None, 0.5, 1)) as execute:
            plan = capture_kaveon_plan(object(), "http://engine", {"h": "v"}, "SELECT 1")

        execute.assert_called_once_with(
            mock.ANY, "http://engine", {"h": "v"}, "EXPLAIN (TYPE DISTRIBUTED) SELECT 1",
        )
        self.assertEqual(plan["excerpt"], "kaveon plan")
        self.assertEqual(plan["engine"], "kaveon")

    def test_explain_failure_is_bounded_and_does_not_escape(self):
        record = failed_plan_record(
            engine="kaveon", statement="EXPLAIN SELECT 1", error="x" * 20, max_chars=5,
        )

        self.assertEqual(record["error"], "xxxxx")
        self.assertTrue(record["error_truncated"])


if __name__ == "__main__":
    unittest.main()
