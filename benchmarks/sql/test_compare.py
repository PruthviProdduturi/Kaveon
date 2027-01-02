"""Unit tests for local Trino SQL differential normalization and safety."""

from datetime import date, datetime, timedelta, timezone
from dateutil.relativedelta import relativedelta
from decimal import Decimal
import argparse
import sys
import hashlib
import io
import json
from pathlib import Path
import tempfile
import unittest
from unittest import mock
from urllib.parse import urlsplit

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

from engine.qualification import artifact_identity
from benchmarks.sql import compare as parity


class TrinoSqlParityTests(unittest.TestCase):
    def test_interval_units_and_precision(self):
        self.assertEqual(parity.normalize_value([
            timedelta(days=999999, microseconds=1), timedelta(microseconds=-1),
            relativedelta(years=-2, months=-3), relativedelta(months=14),
        ]), [
            {"interval_microseconds": 999999 * 86400000000 + 1},
            {"interval_microseconds": -1},
            {"interval_months": -27}, {"interval_months": 14},
        ])
        for mixed in (relativedelta(months=2, days=1), relativedelta(year=2000)):
            with self.assertRaises(TypeError):
                parity.normalize_value(mixed)

    def test_progress_survives_legacy_windows_stdout(self):
        with io.TextIOWrapper(io.BytesIO(), encoding="cp1252") as stream:
            with mock.patch.object(sys, "stdout", stream):
                parity.print_case(False, "path 😀")
            stream.flush()
            self.assertEqual(stream.buffer.getvalue().strip(), br"FAIL  path \U0001f600")

    def test_extended_corpus_is_read_only_and_unambiguous(self):
        fixtures = parity.FIXTURE.parent
        cases, _ = parity.load_fixture_set([
            *parity.DEFAULT_FIXTURES, fixtures / "sql-equations.json", *sorted(fixtures.glob("*-signatures.json")),
            fixtures / "statistical-edges.json", fixtures / "padding-edges.json", fixtures / "text-edges.json",
            fixtures / "url-edges.json", fixtures / "text-overloads.json", fixtures / "json-edges.json",
            fixtures / "array-edges.json", fixtures / "arbitrary-edges.json",
            fixtures / "top-n-edges.json",
            fixtures / "map-aggregate-edges.json",
            fixtures / "interval-edges.json",
            fixtures / "number-edges.json",
            fixtures / "temporal-extractors.json",
            fixtures / "calendar-arithmetic.json",
            fixtures / "vector-edges.json",
            fixtures / "sequence-edges.json",
            fixtures / "sequence-batches.json",
            fixtures / "bucket-edges.json",
            fixtures / "distinct-edges.json",
            fixtures / "percentile-edges.json",
            fixtures / "weighted-edges.json",
            fixtures / "substring-edges.json",
            fixtures / "calendar-edges.json",
            fixtures / "epoch-edges.json",
            fixtures / "iso-edges.json",
            fixtures / "distinct-cardinality.json",
            fixtures / "distinct-precision.json",
            fixtures / "keyed-extrema.json", fixtures / "histogram.json",
            fixtures / "numeric-edges.json", fixtures / "bitwise-aggregates.json", fixtures / "regression.json",
        ])
        self.assertGreaterEqual(len(cases), 2324)
        for case in cases:
            self.assertTrue(case["sql"].strip().upper().startswith(("SELECT ", "WITH ", "VALUES ", "(")),
                            case["name"])

    def test_signature_coverage_requires_matching_sql_and_each_round(self):
        row = ["row_number", "bigint", "", "window"]
        other = ["unknown", "bigint", "", "scalar"]
        probe = next(case for case in parity.load_cases(parity.FIXTURE.parent / "window-signatures.json")
                     if case["name"] == "row_number() -> bigint")
        result = {"columns": [{"type": "bigint"}], "rows": [[1]]}
        run = dict(probe, round=1, outcome="exact", reference_stable=True,
                   reference=result, kaveon=result)
        def counts(*runs):
            return parity.signature_coverage([row, row, other], runs, 2)["counts"]
        second = dict(run, round=2)
        self.assertEqual(counts(run, second), {
            "exact": 1, "contracted": 0, "failed": 0, "unprobed": 1,
        })
        self.assertEqual(counts(run, run)["failed"], 1)
        self.assertEqual(counts(run)["failed"], 1)
        self.assertEqual(counts(dict(run, sql="SELECT 1"))["unprobed"], 2)
        self.assertEqual(counts(run, dict(second, reference_stable=False))["failed"], 1)
        self.assertEqual(counts(run, dict(second, kaveon={}))["failed"], 1)
        error = {"error": {"type": "USER_ERROR"}}
        self.assertEqual(counts(run, dict(second, reference=error, kaveon=error))["failed"], 1)

    def test_invariant_probe_qualifies_nonstable_function_output_signature(self):
        signature = "now() -> timestamp(3) with time zone"
        probe = next(
            case for case in parity.load_cases(parity.FIXTURE.parent / "clock-signatures.json")
            if signature in case.get("covers_signatures", [])
        )
        result = {"columns": [{"type": "boolean"}], "rows": [[True]]}
        run = dict(probe, round=1, outcome="exact", reference_stable=True,
                   reference=result, kaveon=result)
        coverage = parity.signature_coverage(
            [["now", "timestamp(3) with time zone", "", "scalar"]], [run], 1,
        )
        self.assertEqual(coverage["counts"], {
            "exact": 0, "contracted": 1, "failed": 0, "unprobed": 0,
        })

    def test_nondeterministic_function_contract_is_counted_separately(self):
        coverage = parity.signature_coverage(
            [["random", "double", "", "scalar"]], [], 1,
            contracted_signatures={"random() -> double": True},
        )
        self.assertEqual(coverage["counts"], {
            "exact": 0, "contracted": 1, "failed": 0, "unprobed": 0,
        })

    def test_shared_failures_are_not_parity(self):
        for failure in ({"error": {"type": "INTERNAL_ERROR"}}, {"client_http_error": {"status": 500}},
                        {"client_failure": {"name": "TimeoutError"}}, {"client_protocol_error": {}}):
            self.assertFalse(parity.compare_outcomes(failure, failure))
        self.assertFalse(parity.compare_outcomes({"columns": [], "rows": [[True]]},
                                                 {"columns": [], "rows": [[1]]}))

    def test_declared_integer_overload_is_reported_as_extension(self):
        case = {
            "expected_reference_error": {
                "name": "FUNCTION_NOT_FOUND", "type": "USER_ERROR", "code": 6,
            },
            "expected_kaveon_type": "integer",
            "expected": 8,
        }
        reference = {"error": dict(case["expected_reference_error"])}
        candidate = {"columns": [{"name": "probe", "type": "integer"}], "rows": [[8]]}
        self.assertFalse(parity.compare_outcomes(reference, candidate))
        self.assertTrue(parity.matches_expected_extension(case, reference, candidate))
        self.assertFalse(parity.matches_expected_extension(
            case, reference, {"columns": [{"name": "probe", "type": "bigint"}], "rows": [[8]]},
        ))
        self.assertFalse(parity.matches_expected_extension(
            case, {"error": {"name": "INVALID_FUNCTION_ARGUMENT", "type": "USER_ERROR", "code": 7}}, candidate,
        ))

    def test_declared_char_reverse_result_is_reported_as_extension(self):
        case = {
            "expected_reference_error": {
                "name": "GENERIC_INTERNAL_ERROR", "type": "INTERNAL_ERROR", "code": 65536,
            },
            "expected_kaveon_type": "char(6)",
            "expected": " a a  ",
        }
        reference = {"error": dict(case["expected_reference_error"])}
        candidate = {"columns": [{"name": "probe", "type": "char(6)"}], "rows": [[" a a  "]]}
        self.assertFalse(parity.compare_outcomes(reference, candidate))
        self.assertTrue(parity.matches_expected_extension(case, reference, candidate))
        self.assertFalse(parity.matches_expected_extension(
            case, reference, {"columns": [{"name": "probe", "type": "char(6)"}], "rows": [["  a a "]]}
        ))

    def test_declared_json_negative_index_null_is_reported_as_extension(self):
        case = {
            "expected_reference_error": {
                "name": "GENERIC_INTERNAL_ERROR", "type": "INTERNAL_ERROR", "code": 65536,
            },
            "expected_kaveon_type": "json",
            "expected": None,
        }
        reference = {"error": dict(case["expected_reference_error"])}
        candidate = {"columns": [{"name": "probe", "type": "json"}], "rows": [[None]]}
        self.assertFalse(parity.compare_outcomes(reference, candidate))
        self.assertTrue(parity.matches_expected_extension(case, reference, candidate))

    def test_parallel_batch_keeps_order_and_failure_without_sensitive_details(self):
        def execute(origin, sql, **options):
            if sql == "second":
                raise TimeoutError("secret")
            return sql
        with mock.patch.object(parity, "run_query", side_effect=execute):
            results = parity.run_batch(None, [{"sql": s} for s in ("first", "second", "third")],
                                       2, kaveon=False)
        self.assertEqual(results, ["first", {"client_failure": {"name": "TimeoutError"}}, "third"])

    def test_batch_owns_transport_but_opens_fresh_sql_connections(self):
        origin = parity.urlsplit("http://127.0.0.1:18080")
        transport = mock.Mock()
        with mock.patch.object(parity.requests, "Session", return_value=transport) as session, \
                mock.patch.object(parity, "connect", side_effect=TimeoutError("private")) as connect:
            cases = [{"sql": "SELECT 1"}, {"sql": "SELECT 2"}]
            results = parity.run_batch(origin, cases, 1, kaveon=False)
        session.assert_called_once_with()
        self.assertEqual(connect.call_count, 2)
        for call in connect.call_args_list:
            self.assertIs(call.kwargs["http_session"], transport)
        self.assertEqual(transport.cookies.clear.call_count, 2)
        transport.close.assert_called_once_with()
        self.assertEqual(results, [{"client_failure": {"name": "TimeoutError"}}] * 2)

    def test_image_identity_requires_full_immutable_digest(self):
        digest = "sha256:" + "a" * 64
        self.assertEqual(artifact_identity.image_id(digest), digest)
        for invalid in ("latest", "sha256:abc", "sha256:" + "A" * 64, digest + "extra"):
            with self.subTest(invalid=invalid), self.assertRaises(argparse.ArgumentTypeError):
                artifact_identity.image_id(invalid)

    def test_binary_fingerprint_streams_and_matches_sha256(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "engine.bin"
            path.write_bytes(b"kaveon-engine qualification fixture")
            self.assertEqual(parity.sha256_file(path), hashlib.sha256(path.read_bytes()).hexdigest())

    @mock.patch.object(parity.requests, "get")
    def test_reference_version_override_keeps_483_as_default(self, get):
        get.return_value.json.return_value = {"nodeVersion": {"version": "484"}}
        origin = parity.local_endpoint("http://127.0.0.1:18081")
        self.assertEqual(parity.verify_reference_version(origin, "484"), "484")
        with self.assertRaisesRegex(ValueError, "Expected local Trino 483, found 484"):
            parity.verify_trino_version(origin)
        self.assertEqual(get.call_count, 2)

    def test_endpoints_must_be_loopback_origins(self):
        for address in ("http://localhost:18080", "http://127.0.0.1:8081", "https://[::1]:8443/"):
            self.assertEqual(parity.local_endpoint(address).hostname, urlsplit(address).hostname)

        for address in (
            "https://example.com",
            "https://kaveon.azurecontainerapps.io",
            "http://10.0.0.5:8080",
            "http://localhost.evil.example",
            "http://user:secret@127.0.0.1:8080",
            "http://127.0.0.1:8080/path",
        ):
            with self.subTest(address=address), self.assertRaises(argparse.ArgumentTypeError):
                parity.local_endpoint(address)

    @mock.patch.object(parity.requests, "post")
    def test_kaveon_result_origin_preflight_accepts_matching_urls(self, post):
        post.return_value.status_code = 200
        post.return_value.json.return_value = {
            "state": "FINISHED",
            "infoUri": "http://127.0.0.1:18081/v1/trino/query/id",
            "nextUri": "http://127.0.0.1:18081/v1/trino/query/id/results/0",
            "partialCancelUri": "http://127.0.0.1:18081/v1/trino/query/id",
        }
        parity.verify_kaveon_result_origin(parity.local_endpoint("http://127.0.0.1:18081"))
        self.assertEqual(post.call_args.kwargs["data"], "SELECT 1")

    @mock.patch.object(parity.requests, "post")
    def test_kaveon_result_origin_preflight_rejects_wrong_advertised_port(self, post):
        post.return_value.status_code = 200
        post.return_value.json.return_value = {
            "state": "FINISHED",
            "infoUri": "http://localhost:8080/v1/trino/query/id",
            "nextUri": "http://localhost:8080/v1/trino/query/id/results/0",
        }
        with self.assertRaisesRegex(ValueError, "KAVEON_TRINO_PUBLIC_ORIGIN"):
            parity.verify_kaveon_result_origin(parity.local_endpoint("http://127.0.0.1:18081"))

    def test_decimal_temporal_nan_and_nested_values_normalize(self):
        value = {
            "amount": Decimal("1.20"),
            "day": date(2026, 11, 27),
            "instant": datetime(2026, 11, 27, 12, tzinfo=timezone.utc),
            "not_a_number": float("nan"),
        }
        normalized = parity.normalize_value(value)
        self.assertEqual(normalized["map_entries"][0][1], {"decimal": "1.20"})
        self.assertIn({"date": "2026-11-27"}, [item[1] for item in normalized["map_entries"]])
        self.assertIn({"timestamp_tz_utc": "2026-11-27T12:00:00+00:00"}, [item[1] for item in normalized["map_entries"]])
        self.assertIn({"float": "NaN"}, [item[1] for item in normalized["map_entries"]])

    def test_map_key_order_is_ignored_but_array_order_is_preserved(self):
        first = parity.normalize_value({"b": [1, 2], "a": [3]})
        second = parity.normalize_value({"a": [3], "b": [1, 2]})
        self.assertEqual(first, second)
        self.assertNotEqual(parity.normalize_value([1, 2]), parity.normalize_value([2, 1]))

    def test_unordered_rows_compare_as_multiset_and_keep_duplicates(self):
        columns = [{"name": "x", "type": "bigint", "typeSignature": {"rawType": "bigint"}}]
        actual = parity.normalize_success([(2,), (1,), (2,), (None,)], columns, ordered=False)
        expected = parity.normalize_success([(None,), (2,), (2,), (1,)], columns, ordered=False)
        self.assertTrue(parity.compare_outcomes(expected, actual))
        missing_duplicate = parity.normalize_success([(None,), (2,), (1,)], columns, ordered=False)
        self.assertFalse(parity.compare_outcomes(expected, missing_duplicate))

    def test_ordered_rows_and_schema_are_exact(self):
        columns = [{"name": "x", "type": "bigint", "typeSignature": {"rawType": "bigint"}}]
        reference = parity.normalize_success([(1,), (2,)], columns)
        reversed_rows = parity.normalize_success([(2,), (1,)], columns)
        self.assertFalse(parity.compare_outcomes(reference, reversed_rows))

        different_type = parity.normalize_success(
            [(1,), (2,)], [{"name": "x", "type": "integer", "typeSignature": {"rawType": "integer"}}]
        )
        self.assertFalse(parity.compare_outcomes(reference, different_type))

    def test_error_identity_is_compared_and_error_success_mismatch_fails(self):
        error = {"error": {"name": "INVALID_CAST_ARGUMENT", "type": "USER_ERROR", "code": 9}}
        self.assertTrue(parity.compare_outcomes(error, dict(error)))
        self.assertFalse(parity.compare_outcomes(error, {"columns": [], "rows": []}))
        self.assertFalse(parity.compare_outcomes(error, {"error": {"name": "OTHER", "type": "USER_ERROR", "code": 9}}))

    def test_internal_reference_errors_can_be_stable_without_counting_as_parity(self):
        error = {"error": {"name": "GENERIC_INTERNAL_ERROR", "type": "INTERNAL_ERROR", "code": 65536}}
        changed = {"error": {"name": "GENERIC_INTERNAL_ERROR", "type": "INTERNAL_ERROR", "code": 65537}}
        self.assertTrue(parity.stable_reference_result(error, dict(error)))
        self.assertFalse(parity.stable_reference_result(error, changed))
        self.assertFalse(parity.compare_outcomes(error, dict(error)))

    def test_malformed_protocol_metadata_is_reported_and_cursor_cleanup_failure_is_contained(self):
        class Cursor:
            def execute(self, _sql):
                raise KeyError("typeSignature")

            def close(self):
                raise RuntimeError("cancel used an invalid relative nextUri")

        class Connection:
            def cursor(self):
                return Cursor()

            def close(self):
                return None

        with mock.patch.object(parity, "connect", return_value=Connection()):
            result = parity.run_query(
                parity.local_endpoint("http://127.0.0.1:8081"),
                "SELECT 1",
                kaveon=True,
            )
        self.assertEqual(result["client_protocol_error"]["name"], "KeyError")
        self.assertIn("typeSignature", result["client_protocol_error"]["message"])

    def test_http_failures_are_sanitized_per_case(self):
        class Cursor:
            def execute(self, _sql):
                raise parity.HttpError("error 507: sensitive backend detail")

            def close(self):
                return None

        class Connection:
            def cursor(self):
                return Cursor()

            def close(self):
                return None

        with mock.patch.object(parity, "connect", return_value=Connection()):
            result = parity.run_query(
                parity.local_endpoint("http://127.0.0.1:8081"), "SELECT 1", kaveon=True,
            )
        self.assertEqual(result, {"client_http_error": {"name": "HttpError", "status": 507}})

    def test_optional_kaveon_catalog_and_schema_are_forwarded_to_client(self):
        captured = {}

        class Cursor:
            _query = type("Query", (), {"columns": []})()

            def execute(self, _sql):
                return None

            def fetchall(self):
                return []

            def close(self):
                return None

        class Connection:
            def cursor(self):
                return Cursor()

            def close(self):
                return None

        def fake_connect(**options):
            captured.update(options)
            return Connection()

        with mock.patch.object(parity, "connect", side_effect=fake_connect):
            parity.run_query(
                parity.local_endpoint("http://127.0.0.1:8081"),
                "SELECT 1",
                kaveon=True,
                catalog="KaveonDB",
                schema="system",
            )

        self.assertEqual(captured["catalog"], "KaveonDB")
        self.assertEqual(captured["schema"], "system")

    def test_loopback_bearer_token_uses_local_http_transport(self):
        captured = {}

        class Cursor:
            _query = type("Query", (), {"columns": []})()

            def execute(self, _sql):
                return None

            def fetchall(self):
                return []

            def close(self):
                return None

        class Connection:
            def cursor(self):
                return Cursor()

            def close(self):
                return None

        transport = mock.Mock()
        transport.headers = {}

        def fake_connect(**options):
            captured.update(options)
            return Connection()

        with mock.patch.object(parity, "connect", side_effect=fake_connect):
            parity.run_query(
                parity.local_endpoint("http://127.0.0.1:18081"),
                "SELECT 1",
                kaveon=True,
                token="local-test-token",
                transport=transport,
            )

        self.assertEqual(transport.headers["Authorization"], "Bearer local-test-token")
        self.assertIs(captured["http_session"], transport)
        self.assertNotIn("auth", captured)

    def test_bearer_token_is_not_sent_over_non_loopback_http(self):
        with self.assertRaisesRegex(ValueError, "limited to loopback"):
            parity.run_query(
                urlsplit("http://example.invalid:8081"),
                "SELECT 1",
                kaveon=True,
                token="local-test-token",
            )

    def test_frozen_fixture_has_unique_read_only_cases(self):
        cases = parity.load_cases()
        self.assertGreaterEqual(len(cases), 12)
        self.assertEqual(len({case["name"] for case in cases}), len(cases))
        self.assertTrue(all(case["sql"].lstrip().upper().startswith(("SELECT", "WITH")) for case in cases))

    def test_higher_order_array_functions_have_external_differential_cases(self):
        cases = {case["name"]: case["sql"].upper() for case in parity.load_cases()}
        self.assertIn("TRANSFORM preserves null array elements and bigint result type", cases)
        self.assertIn("FILTER lambda uses three-valued predicate semantics", cases)
        self.assertIn("REDUCE lambda handles null elements explicitly", cases)
        self.assertIn("ZIP_WITH pads the shorter array with null", cases)
        self.assertIn("CAST(NULL AS BIGINT)", cases["TRANSFORM preserves null array elements and bigint result type"])
        self.assertIn("X -> X > 1", cases["FILTER lambda uses three-valued predicate semantics"])
        self.assertIn("COALESCE(X, CAST(0 AS BIGINT))", cases["REDUCE lambda handles null elements explicitly"])
        self.assertIn("ZIP_WITH(ARRAY[1, 2], ARRAY[10]", cases["ZIP_WITH pads the shorter array with null"])

    def test_fixture_snapshot_override_loads_an_isolated_case_set(self):
        cases = [{"name": "snapshot case", "sql": "SELECT 1"}]
        with tempfile.TemporaryDirectory() as directory:
            fixture = Path(directory) / "snapshot.json"
            fixture.write_text(json.dumps(cases), encoding="utf-8")
            self.assertEqual(parity.load_cases(fixture), cases)

    def test_fixture_set_combines_cases_and_records_each_digest(self):
        with tempfile.TemporaryDirectory() as directory:
            first = Path(directory) / "first.json"
            second = Path(directory) / "second.json"
            first.write_text(json.dumps([{"name": "one", "sql": "SELECT 1"}]), encoding="utf-8")
            second.write_text(json.dumps([{"name": "two", "sql": "SELECT 2"}]), encoding="utf-8")

            cases, manifest = parity.load_fixture_set([first, second])

        self.assertEqual([case["name"] for case in cases], ["one", "two"])
        self.assertEqual([item["name"] for item in manifest], ["first.json", "second.json"])
        self.assertEqual([item["cases"] for item in manifest], [1, 1])
        self.assertTrue(all(len(item["sha256"]) == 64 for item in manifest))

    def test_fixture_set_rejects_duplicate_case_names_across_suites(self):
        with tempfile.TemporaryDirectory() as directory:
            first = Path(directory) / "first.json"
            second = Path(directory) / "second.json"
            first.write_text(json.dumps([{"name": "duplicate", "sql": "SELECT 1"}]), encoding="utf-8")
            second.write_text(json.dumps([{"name": "duplicate", "sql": "SELECT 2"}]), encoding="utf-8")

            with self.assertRaisesRegex(ValueError, "Duplicate SQL parity case name across fixtures"):
                parity.load_fixture_set([first, second])

    def test_default_differential_includes_relational_suite(self):
        self.assertEqual(
            [path.name for path in parity.DEFAULT_FIXTURES],
            ["trino-sql-parity.json", "trino-relational-parity.json"],
        )
        cases, manifest = parity.load_fixture_set(parity.DEFAULT_FIXTURES)
        self.assertEqual(len(cases), 153)
        self.assertEqual([item["cases"] for item in manifest], [102, 51])

    def test_relational_fixture_is_bounded_named_and_read_only(self):
        fixture = Path(__file__).parent / "fixtures" / "trino-relational-parity.json"
        cases = parity.load_cases(fixture)
        names = {case["name"] for case in cases}
        self.assertGreaterEqual(len(cases), 40)
        self.assertLessEqual(len(cases), 60)
        self.assertEqual(len(names), len(cases))
        self.assertTrue(all(case["name"].strip() for case in cases))
        self.assertTrue(all(case["sql"].lstrip().upper().startswith(("SELECT", "WITH")) for case in cases))
        self.assertTrue({
            "UNION ALL widens integer types and preserves NULL multiplicity",
            "JOIN USING exposes one coalesced key column",
            "GROUPING identifies data NULL separately from rollup NULL",
            "GROUPS frame advances by peer groups",
            "OFFSET FETCH WITH TIES counts peers after the offset",
        }.issubset(names))

    def test_json_semantics_matrix_keeps_supported_edge_cases(self):
        names = {case["name"] for case in parity.load_cases()}
        self.assertTrue({
            "JSON_VALUE and JSON_QUERY nested selections",
            "JSON_QUERY empty and scalar shape",
            "JSON_VALUE returning coercion and defaults",
            "JSON_VALUE JSON null missing and non-scalar actions",
            "JSON_EXISTS null missing and malformed actions",
            "JSON_ARRAY explicit null inclusion and omission",
            "JSON_OBJECT explicit null inclusion and omission",
            "JSON_VALUE ON ERROR error identity",
            "JSON_VALUE malformed input error identity",
        }.issubset(names))

    def test_known_gap_frontier_has_named_read_only_reproducers(self):
        cases = parity.load_cases(parity.KNOWN_GAPS_FIXTURE)
        self.assertEqual(len({case["name"] for case in cases}), len(cases))
        self.assertTrue(all(case["sql"].lstrip().upper().startswith(("SELECT", "WITH")) for case in cases))
        self.assertTrue(all(case.get("expected_gap", "").strip() for case in cases))

    def test_ordered_array_agg_with_independent_key_is_in_exact_corpus(self):
        cases = parity.load_cases()
        names = {case["name"] for case in cases}
        gaps = {case["name"] for case in parity.load_cases(parity.KNOWN_GAPS_FIXTURE)}
        self.assertIn("ARRAY_AGG ordered BIGINT values, nulls, and independent key", names)
        self.assertIn("ARRAY_AGG accepts 17 mixed ordering keys", names)
        self.assertNotIn("ARRAY_AGG ordered values and nulls", gaps)
        self.assertNotIn("ARRAY_AGG more than 16 order keys", gaps)
        self.assertNotIn("ARRAY_AGG accepts 17 mixed ordering keys", gaps)
        self.assertNotIn("ARRAY_AGG multiple order keys", gaps)

    def test_array_agg_distinct_is_in_the_exact_corpus(self):
        names = {case["name"] for case in parity.load_cases()}
        gaps = {case["name"] for case in parity.load_cases(parity.KNOWN_GAPS_FIXTURE)}
        self.assertIn("ARRAY_AGG DISTINCT deduplicates values and NULL", names)
        self.assertNotIn("ARRAY_AGG DISTINCT", gaps)

    def test_array_agg_filter_fixture_pins_null_filter_and_sibling_aggregate_semantics(self):
        case = next(
            case for case in parity.load_cases()
            if case["name"] == "ARRAY_AGG FILTER retains included NULL and leaves sibling aggregate unfiltered"
        )
        sql = case["sql"].lower()
        self.assertEqual(sql.count("array_agg("), 2)
        self.assertEqual(sql.count("filter (where"), 1)
        self.assertIn("filter (where keep)", sql)
        self.assertIn("(2, cast(null as bigint), true)", sql)
        self.assertIn("(3, cast(2 as bigint), false)", sql)
        self.assertIn("(4, cast(3 as bigint), cast(null as boolean))", sql)

        expected = case["expected_trino"]
        self.assertEqual(
            [column["name"] for column in expected["columns"]],
            ["filtered_values", "all_values"],
        )
        self.assertEqual(
            [column["type"] for column in expected["columns"]],
            ["array(bigint)", "array(bigint)"],
        )
        for column in expected["columns"]:
            signature = column["typeSignature"]
            self.assertEqual(signature["rawType"], "array")
            self.assertEqual(signature["arguments"][0]["kind"], "TYPE")
            self.assertEqual(
                signature["arguments"][0]["value"],
                {"rawType": "bigint", "arguments": []},
            )
        self.assertEqual(
            expected["rows"],
            [[[1, None, 4], [1, None, 2, 3, 4]]],
        )
        normalized = parity.normalize_success(
            expected["rows"], expected["columns"], ordered=True,
        )
        self.assertEqual(normalized["columns"], parity.normalize_columns(expected["columns"]))

    def test_array_agg_filter_fixture_keeps_same_call_with_different_order_keys_distinct(self):
        case = next(
            case for case in parity.load_cases()
            if case["name"] == "ARRAY_AGG FILTER with identical values and predicate keeps distinct orderings"
        )
        sql = case["sql"].lower()
        self.assertEqual(sql.count("array_agg("), 2)
        self.assertEqual(sql.count("filter (where keep)"), 2)
        self.assertIn("array_agg(v order by a)", sql)
        self.assertIn("array_agg(v order by b)", sql)
        expected = case["expected_trino"]
        self.assertEqual([column["name"] for column in expected["columns"]], ["by_a", "by_b"])
        self.assertEqual([column["type"] for column in expected["columns"]], ["array(bigint)"] * 2)
        self.assertEqual(expected["rows"], [[[20, 10], [10, 20]]])
        normalized = parity.normalize_success(
            expected["rows"], expected["columns"], ordered=True,
        )
        self.assertEqual(normalized["columns"], parity.normalize_columns(expected["columns"]))

    def test_approx_distinct_bigint_is_in_the_exact_differential_corpus(self):
        names = {case["name"] for case in parity.load_cases()}
        known_gaps = {case["name"] for case in parity.load_cases(parity.KNOWN_GAPS_FIXTURE)}
        self.assertIn("APPROX_DISTINCT returns Trino BIGINT", names)
        self.assertNotIn("APPROX_DISTINCT result type", known_gaps)

    def test_map_concat_key_width_is_in_the_exact_differential_corpus(self):
        names = {case["name"] for case in parity.load_cases()}
        known_gaps = {case["name"] for case in parity.load_cases(parity.KNOWN_GAPS_FIXTURE)}
        self.assertIn("MAP_CONCAT unifies bounded and unbounded key widths", names)
        self.assertNotIn("MAP_CONCAT bounded varchar key result signature", known_gaps)

    def test_stddev_variance_aliases_and_distinct_are_in_the_exact_corpus(self):
        names = {case["name"] for case in parity.load_cases()}
        gaps = {case["name"] for case in parity.load_cases(parity.KNOWN_GAPS_FIXTURE)}
        self.assertIn("STDDEV and VAR aliases with sample and population semantics", names)
        self.assertIn("STDDEV and VAR DISTINCT deduplicate values and ignore NULL", names)
        self.assertNotIn("STDDEV and VAR DISTINCT aggregates", gaps)


if __name__ == "__main__":
    unittest.main()
