"""Unit tests for exact normalization in the stock Trino client contract."""

from datetime import datetime, timedelta, timezone
from decimal import Decimal
import json
from contextlib import redirect_stdout
import io
from pathlib import Path
import tempfile
import unittest
import argparse
import uuid
from unittest import mock
from urllib.parse import urlsplit
from trino.mapper import (
    DecimalValueMapper,
    IntervalDayToSecondMapper,
    IntervalYearToMonthMapper,
    IntegerValueMapper,
    MapValueMapper,
    RowMapperFactory,
    StringValueMapper,
)

try:
    from . import artifact_identity, trino_client_contract as contract
except ImportError:
    import artifact_identity
    import trino_client_contract as contract


class TrinoClientContractTests(unittest.TestCase):
    def test_git_metadata_is_optional_when_runner_has_no_repository_checkout(self):
        with mock.patch.object(contract.Path, "resolve", return_value=Path("/qualification/trino_client_contract.py")):
            self.assertIsNone(contract.git_value("status", "--porcelain"))

    def test_missing_trino_type_signature_is_logged_without_relaxing_stock_client(self):
        columns = [{"name": "answer", "type": "bigint"}]
        output = io.StringIO()
        with redirect_stdout(output), self.assertRaises(KeyError):
            contract.RowMapperFactory().create(columns, legacy_primitive_types=False)
        self.assertIn(json.dumps(columns, separators=(",", ":")), output.getvalue())

    @mock.patch.object(contract, "_run", side_effect=KeyError("typeSignature"))
    def test_unexpected_dbapi_schema_error_becomes_a_case_failure(self, run):
        result = contract.run(contract.endpoint("http://127.0.0.1:18080"), "SELECT 1", kaveon=False)
        self.assertEqual(result, {"client_error": {"type": "KeyError", "detail": "typeSignature"}})
        run.assert_called_once()

    def test_image_identity_requires_full_immutable_digest(self):
        digest = "sha256:" + "b" * 64
        self.assertEqual(artifact_identity.image_id(digest), digest)
        with self.assertRaises(argparse.ArgumentTypeError):
            artifact_identity.image_id("kaveon-engine:latest")

    @mock.patch.object(contract.requests, "get")
    def test_reference_version_can_be_overridden_but_is_checked_exactly(self, get):
        get.return_value.json.return_value = {"nodeVersion": {"version": "484"}}
        origin = contract.endpoint("http://127.0.0.1:18081")
        self.assertEqual(contract.verify_reference_version(origin, "484"), "484")
        with self.assertRaisesRegex(ValueError, "Expected reference version 483, found 484"):
            contract.verify_reference_version(origin)
        self.assertEqual(get.call_count, 2)

    @mock.patch.object(contract.requests, "get")
    def test_reference_version_probe_uses_tls_and_trino_auth(self, get):
        get.return_value.json.return_value = {"nodeVersion": {"version": "483"}}
        origin = contract.endpoint("https://trino.kaveon.svc.cluster.local:8443", allow_cluster_services=True)
        contract.verify_reference_version(
            origin, verify="/trino-tls/ca.crt", auth=("qualification", "secret"),
        )
        self.assertEqual(get.call_args.kwargs["verify"], "/trino-tls/ca.crt")
        self.assertEqual(get.call_args.kwargs["auth"], ("qualification", "secret"))

    @mock.patch.object(contract._time, "sleep")
    @mock.patch.object(contract.requests, "get")
    def test_reference_version_waits_for_transient_coordinator_startup(self, get, sleep):
        ready = mock.Mock(status_code=200)
        ready.json.return_value = {"nodeVersion": {"version": "483"}}
        get.side_effect = [contract.requests.ConnectionError("connection refused"), ready]
        origin = contract.endpoint("https://trino.kaveon.svc.cluster.local:8443",
                                   allow_cluster_services=True)
        self.assertEqual(contract.verify_reference_version(origin), "483")
        self.assertEqual(get.call_count, 2)
        sleep.assert_called_once()

    def test_endpoints_must_be_loopback_origins(self):
        for address in ("http://localhost:18080", "http://127.0.0.1:8081", "https://[::1]:8443/"):
            self.assertEqual(contract.endpoint(address).hostname, urlsplit(address).hostname)
        for address in (
            "https://example.com",
            "http://10.0.0.5:8080",
            "http://localhost.evil.example:8080",
            "http://user:secret@127.0.0.1:8080",
            "http://127.0.0.1:8080/path",
            "http://127.0.0.1:8080/?token=secret",
        ):
            with self.subTest(address=address), self.assertRaises(argparse.ArgumentTypeError):
                contract.endpoint(address)

    def test_cluster_mode_allows_only_https_in_cluster_service_dns(self):
        origin = contract.endpoint(
            "https://kaveon-coordinator.kaveon.svc.cluster.local:8080",
            allow_cluster_services=True,
        )
        self.assertEqual(origin.hostname, "kaveon-coordinator.kaveon.svc.cluster.local")
        for address in (
            "http://kaveon-coordinator.kaveon.svc.cluster.local:8080",
            "https://example.com",
            "https://untrusted.namespace.proxy.svc.cluster.local:8443",
            "https://service.svc.cluster.local:8443",
            "https://10.0.0.5:8080",
        ):
            with self.subTest(address=address), self.assertRaises(argparse.ArgumentTypeError):
                contract.endpoint(address, allow_cluster_services=True)

    def test_security_file_requires_single_or_explicitly_selected_principal(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "security.json"
            path.write_text(json.dumps({"principals": [
                {"principal": "admin", "role": "admin", "token": "admin-secret"},
                {"principal": "qualification", "role": "admin", "token": "qualification-secret"},
            ]}), encoding="utf-8")
            self.assertEqual(
                contract.load_kaveon_token(security_file=path, principal="qualification"),
                "qualification-secret",
            )
            with self.assertRaisesRegex(ValueError, "Select exactly one"):
                contract.load_kaveon_token(security_file=path)
            path.write_text(json.dumps({"principals": [
                {"principal": "sole-admin", "role": "admin", "token": "sole-secret"},
            ]}), encoding="utf-8")
            self.assertEqual(contract.load_kaveon_token(security_file=path), "sole-secret")
            path.write_text(json.dumps({"principals": [
                {"principal": "qualification", "token": "first"},
                {"principal": "qualification", "token": "second"},
            ]}), encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "Select exactly one"):
                contract.load_kaveon_token(security_file=path, principal="qualification")

    def test_token_file_and_environment_token_are_trimmed_and_empty_token_rejected(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "token"
            path.write_text("  from-file\n", encoding="utf-8")
            self.assertEqual(contract.load_kaveon_token(token_file=path), "from-file")
        self.assertEqual(contract.load_kaveon_token(token_env=" from-env "), "from-env")
        with self.assertRaisesRegex(ValueError, "token is empty"):
            contract.load_kaveon_token(token_env="  ")

    def test_nan_and_infinities_compare_by_ieee_semantics(self):
        self.assertTrue(contract.equivalent(float("nan"), float("nan")))
        self.assertTrue(contract.equivalent(float("inf"), float("inf")))
        self.assertFalse(contract.equivalent(float("inf"), float("-inf")))
        self.assertFalse(contract.equivalent(float("nan"), float("inf")))

    def test_scalar_and_container_types_remain_strict(self):
        self.assertFalse(contract.equivalent(True, 1))
        self.assertFalse(contract.equivalent([1], (1,)))
        self.assertFalse(contract.equivalent(1.0, 1))

    def test_division_by_zero_error_message_normalization_is_explicit(self):
        self.assertEqual(contract.normalize_error_message("Division by zero"), "division by zero")
        self.assertEqual(contract.normalize_error_message("arrow: Divide by zero error"), "division by zero")
        self.assertEqual(contract.normalize_error_message("  DIVISION   BY ZERO. "), "division by zero")
        self.assertEqual(contract.normalize_error_message("invalid denominator"), "invalid denominator")

        expected = {
            "name": "DIVISION_BY_ZERO",
            "code": 8,
            "type": "USER_ERROR",
            "message_normalized": "division by zero",
        }
        self.assertTrue(contract.expected_error_matches(expected, expected))
        self.assertFalse(contract.expected_error_matches(
            {**expected, "code": 9}, expected,
        ))
        self.assertTrue(contract.expected_error_matches(
            {**expected, "message_normalized": "divide by zero"}, expected,
        ))
        trino_error = {"error": expected}
        kaveon_error = {"error": {
            **expected,
            "message_normalized": contract.normalize_error_message("arrow: Divide by zero error"),
        }}
        self.assertTrue(contract.results_match(trino_error, kaveon_error))
        self.assertFalse(contract.results_match(
            trino_error,
            {"error": {**kaveon_error["error"], "code": 9}},
        ))

    def test_declared_decimal_error_message_is_captured_and_compared_normalized(self):
        expected = {
            "name": "NUMERIC_VALUE_OUT_OF_RANGE",
            "code": 19,
            "type": "USER_ERROR",
            "message_normalized": "Decimal overflow",
        }
        reference = {
            **expected,
            "message_normalized": contract.normalize_error_message("Decimal overflow"),
        }
        actual = {
            **expected,
            "message_normalized": contract.normalize_error_message("decimal   overflow."),
        }
        self.assertTrue(contract.expected_error_matches(reference, expected))
        self.assertTrue(contract.expected_error_matches(actual, expected))
        self.assertFalse(contract.expected_error_matches(
            {**actual, "message_normalized": "Decimal underflow"}, expected,
        ))

    def test_nested_rows_maps_arrays_and_temporal_offsets_compare(self):
        instant = datetime.fromisoformat("2026-10-13T12:34:56.123456+05:30")
        value = ({"a": [1, None], "b": []}, ("ready", instant))
        same = ({"b": [], "a": [1, None]}, ("ready", instant))
        changed = ({"b": [], "a": [1, 0]}, ("ready", instant))
        self.assertTrue(contract.equivalent(value, same))
        self.assertFalse(contract.equivalent(value, changed))

    def test_stock_trino_mapper_decodes_numeric_map_keys_from_json_object(self):
        mapper = MapValueMapper(IntegerValueMapper(), StringValueMapper())
        self.assertEqual(mapper.map({"7": "east"}), {7: "east"})

    def test_stock_trino_mappers_decode_interval_wire_strings(self):
        year_month = IntervalYearToMonthMapper().map("-1-02")
        self.assertEqual((year_month.years, year_month.months), (-1, -2))
        self.assertEqual(
            IntervalDayToSecondMapper().map("-1 01:01:01.123"),
            -timedelta(days=1, hours=1, minutes=1, seconds=1, milliseconds=123),
        )

    def test_stock_trino_row_mapper_decodes_nested_map_array_and_row_signatures(self):
        columns = [
            {"typeSignature": {"rawType": "map", "arguments": [
                {"kind": "TYPE", "value": {"rawType": "integer", "arguments": []}},
                {"kind": "TYPE", "value": {"rawType": "varchar", "arguments": [
                    {"kind": "LONG", "value": 2**31 - 1},
                ]}},
            ]}},
            {"typeSignature": {"rawType": "array", "arguments": [
                {"kind": "TYPE", "value": {"rawType": "bigint", "arguments": []}},
            ]}},
            {"typeSignature": {"rawType": "row", "arguments": [
                {"kind": "NAMED_TYPE", "value": {"fieldName": {"name": "name", "delimited": False},
                    "typeSignature": {"rawType": "varchar", "arguments": [
                        {"kind": "LONG", "value": 2**31 - 1},
                    ]}}},
                {"kind": "NAMED_TYPE", "value": {"fieldName": {"name": "count", "delimited": False},
                    "typeSignature": {"rawType": "bigint", "arguments": []}}},
            ]}},
            {"typeSignature": {"rawType": "row", "arguments": [
                {"kind": "NAMED_TYPE", "value": {"typeSignature": {"rawType": "integer", "arguments": []}}},
                {"kind": "NAMED_TYPE", "value": {"typeSignature": {"rawType": "varchar", "arguments": [
                    {"kind": "LONG", "value": 2**31 - 1},
                ]}}},
            ]}},
            {"typeSignature": {"rawType": "decimal", "arguments": [
                {"kind": "LONG", "value": 20},
                {"kind": "LONG", "value": 0},
            ]}},
            {"typeSignature": {"rawType": "array", "arguments": [
                {"kind": "TYPE", "value": {"rawType": "decimal", "arguments": [
                    {"kind": "LONG", "value": 11},
                    {"kind": "LONG", "value": 4},
                ]}},
            ]}},
        ]
        mapper = RowMapperFactory().create(columns, legacy_primitive_types=False)
        mapped = mapper.map([[
            {"7": "east"}, [1, 2], ["ready", 2], [4, "x"],
            18_446_744_073_709_551_615, ["123.4500"],
        ]])
        self.assertEqual(mapped[0][0], {7: "east"})
        self.assertEqual(mapped[0][1], [1, 2])
        self.assertEqual(tuple(mapped[0][2]), ("ready", 2))
        self.assertEqual(tuple(mapped[0][3]), (4, "x"))
        self.assertEqual(mapped[0][4], Decimal("18446744073709551615"))
        self.assertEqual(mapped[0][5], [Decimal("123.4500")])
        self.assertEqual(
            DecimalValueMapper().map(18_446_744_073_709_551_615),
            mapped[0][4],
        )

    def test_stock_trino_row_mapper_preserves_duplicate_and_delimited_fields_positionally(self):
        columns = [{"typeSignature": {"rawType": "row", "arguments": [
            {"kind": "NAMED_TYPE", "value": {
                "fieldName": {"name": "first, value", "delimited": True},
                "typeSignature": {"rawType": "integer", "arguments": []},
            }},
            {"kind": "NAMED_TYPE", "value": {
                "fieldName": {"name": "duplicate", "delimited": False},
                "typeSignature": {"rawType": "varchar", "arguments": [
                    {"kind": "LONG", "value": 2**31 - 1},
                ]},
            }},
            {"kind": "NAMED_TYPE", "value": {
                "fieldName": {"name": "duplicate", "delimited": False},
                "typeSignature": {"rawType": "bigint", "arguments": []},
            }},
        ]}}]
        mapper = RowMapperFactory().create(columns, legacy_primitive_types=False)
        mapped = mapper.map([[[4, "left", 7]]])
        self.assertEqual(tuple(mapped[0][0]), (4, "left", 7))

    def test_result_match_requires_schema_and_decoded_values(self):
        columns = [{"name": "x", "type": "real", "typeSignature": {"rawType": "real"}}]
        result = {"columns": columns, "rows": [(float("nan"),)]}
        self.assertTrue(contract.results_match(result, dict(result)))
        self.assertFalse(contract.results_match(
            result,
            {"columns": [{**columns[0], "type": "double"}], "rows": [(float("nan"),)]},
        ))
        self.assertFalse(contract.results_match(result, {"columns": columns, "rows": [(1.0,)]}))

    def test_sql_type_display_casing_is_ignored_but_signature_is_strict(self):
        reference = {
            "columns": [{
                "name": "months",
                "type": "INTERVAL YEAR TO MONTH",
                "typeSignature": {"rawType": "interval year to month", "arguments": []},
            }],
            "rows": [[{"interval_years": 2, "interval_months": 3}]],
        }
        kaveon = {
            "columns": [{
                "name": "months",
                "type": "interval year to month",
                "typeSignature": {"rawType": "interval year to month", "arguments": []},
            }],
            "rows": [[{"interval_years": 2, "interval_months": 3}]],
        }
        self.assertTrue(contract.results_match(reference, kaveon))

        different_signature = json.loads(json.dumps(kaveon))
        different_signature["columns"][0]["typeSignature"]["rawType"] = "interval day to second"
        self.assertFalse(contract.results_match(reference, different_signature))

        different_name = json.loads(json.dumps(kaveon))
        different_name["columns"][0]["name"] = "Months"
        self.assertFalse(contract.results_match(reference, different_name))

    def test_nested_type_display_spacing_is_ignored_but_signature_is_strict(self):
        signature = {"rawType": "map", "arguments": [
            {"kind": "TYPE", "value": {"rawType": "varchar", "arguments": [
                {"kind": "LONG", "value": 2},
            ]}},
            {"kind": "TYPE", "value": {"rawType": "integer", "arguments": []}},
        ]}
        trino_result = {"columns": [{
            "name": "value", "type": "map(varchar(2), integer)", "typeSignature": signature,
        }], "rows": [[{"a": 1}]]}
        kaveon_result = {"columns": [{
            "name": "value", "type": "MAP ( VARCHAR ( 2 ) ,INTEGER)", "typeSignature": signature,
        }], "rows": [[{"a": 1}]]}
        self.assertTrue(contract.results_match(trino_result, kaveon_result))

        different_signature = json.loads(json.dumps(kaveon_result))
        different_signature["columns"][0]["typeSignature"]["arguments"][1]["value"]["rawType"] = "bigint"
        self.assertFalse(contract.results_match(trino_result, different_signature))

    def test_type_display_normalization_preserves_quoted_row_field_whitespace(self):
        self.assertEqual(
            contract.normalize_type_name('row("field, name" integer, x varchar(2))'),
            'row("field, name" integer,x varchar(2))',
        )

    def test_scrubbed_http_failure_is_a_mismatch_not_a_pass(self):
        reference = {"columns": [], "rows": []}
        failure = {"client_error": {"type": "HttpError", "status": 500}}
        self.assertFalse(contract.results_match(failure, reference))

    def test_http_failure_reports_safe_engine_error_identifiers_only(self):
        body = json.dumps({
            "error": {
                "message": "private SQL and value must not appear in the artifact",
                "errorName": "GENERIC_INTERNAL_ERROR",
                "errorCode": 65536,
            },
            "code": "EXECUTION_ERROR",
        }).encode("utf-8")
        error = contract.HttpError(f"error 500: {body!r}")

        result = contract._scrubbed_http_error(error)

        self.assertEqual(result, {
            "type": "HttpError",
            "status": 500,
            "error_name": "GENERIC_INTERNAL_ERROR",
            "error_code": 65536,
            "code": "EXECUTION_ERROR",
        })
        self.assertNotIn("private SQL", json.dumps(result))

        unsafe_body = json.dumps({
            "errorName": "query SELECT secret FROM users",
            "code": "value with customer data",
        }).encode("utf-8")
        unsafe = contract._scrubbed_http_error(
            contract.HttpError(f"error 400: {unsafe_body!r}")
        )
        self.assertEqual(unsafe, {"type": "HttpError", "status": 400})

    @mock.patch.object(contract, "connect")
    def test_run_scrubs_transport_failures_as_mismatches_instead_of_aborting(self, connect):
        cursor = mock.MagicMock()
        cursor.execute.side_effect = contract.TrinoConnectionError(
            "connection lost; bearer_token=must-not-enter-report"
        )
        connection = mock.MagicMock()
        connection.cursor.return_value = cursor
        connect.return_value = connection

        result = contract.run(
            contract.endpoint("http://127.0.0.1:18080"),
            "SELECT 1",
            kaveon=False,
        )

        self.assertEqual(result, {
            "client_error": {"type": "TrinoConnectionError", "status": None},
        })
        self.assertFalse(contract.results_match(result, {"columns": [], "rows": []}))

    @mock.patch.object(contract, "connect")
    def test_run_passes_tls_ca_and_trino_basic_auth_to_stock_client(self, connect):
        cursor = mock.MagicMock()
        cursor.fetchall.return_value = [(1,)]
        cursor._query.columns = [{"name": "_col0", "type": "bigint", "typeSignature": {"rawType": "bigint"}}]
        connection = mock.MagicMock()
        connection.cursor.return_value = cursor
        connect.return_value = connection
        auth = contract.BasicAuthentication("qualification", "secret")

        result = contract.run(
            contract.endpoint("https://127.0.0.1:18443"), "SELECT 1", kaveon=False,
            auth=auth, verify="/tls/trino-ca.crt",
        )

        self.assertEqual(result["rows"], [(1,)])
        self.assertIs(connect.call_args.kwargs["auth"], auth)
        self.assertEqual(connect.call_args.kwargs["verify"], "/tls/trino-ca.crt")

    def test_non_json_protocol_values_have_stable_report_encoding(self):
        self.assertEqual(contract.encode(b"\x00\xff"), {"varbinary_base64": "AP8="})
        self.assertEqual(contract.encode(float("nan")), {"float": "NaN"})
        self.assertEqual(contract.encode(float("inf")), {"float": "Infinity"})
        self.assertEqual(contract.encode(float("-inf")), {"float": "-Infinity"})
        encoded = json.dumps(contract.json_safe({"value": float("nan")}), allow_nan=False)
        self.assertEqual(json.loads(encoded), {"value": {"float": "NaN"}})
        nested = contract.json_safe({"bytes": [b"\x00\xff"]})
        self.assertEqual(nested, {"bytes": [{"varbinary_base64": "AP8="}]})
        self.assertEqual(contract.encode(timedelta(days=3, seconds=14706, microseconds=789000)),
                         {"interval_microseconds": 273906789000})
        self.assertEqual(contract.encode(uuid.UUID("123e4567-e89b-12d3-a456-426614174000")),
                         {"uuid": "123e4567-e89b-12d3-a456-426614174000"})

    def test_fixture_has_unique_read_only_contract_cases(self):
        cases = json.loads(contract.FIXTURE.read_text(encoding="utf-8"))
        self.assertEqual(len({case["name"] for case in cases}), len(cases))
        self.assertTrue(all(case["sql"].lstrip().upper().startswith(("SELECT", "WITH")) for case in cases))
        names = {case["name"] for case in cases}
        self.assertTrue({
            "BOOLEAN result and NULL",
            "DOUBLE finite and non-finite values",
            "untyped NULL result",
            "nested map row and array result",
            "array of decimal values",
            "map with integer key",
            "REAL non-finite values",
            "VARBINARY empty and bytes",
            "timestamp with time zone offset precision",
            "nested nullable arrays",
            "empty and null containers",
            "time with time zone",
            "interval year to month",
            "interval day to second",
            "UUID result type",
            "IPADDRESS result type",
            "HyperLogLog result type",
            "Geometry result type",
        }.issubset(names))
        division_by_zero = next(case for case in cases if case["name"] == "division by zero")
        self.assertEqual(division_by_zero["expected_error"], {
            "name": "DIVISION_BY_ZERO",
            "code": 8,
            "type": "USER_ERROR",
            "message_normalized": "division by zero",
        })


if __name__ == "__main__":
    unittest.main()
