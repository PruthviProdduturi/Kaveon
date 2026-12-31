"""Unit tests for exact normalization in the stock Trino client contract."""

from datetime import datetime, timedelta, timezone
import json
from pathlib import Path
import unittest
import argparse
import tempfile
import uuid
from unittest import mock
from urllib.parse import urlsplit

try:
    from . import artifact_identity, trino_client_contract as contract
except ImportError:
    import artifact_identity
    import trino_client_contract as contract


class TrinoClientContractTests(unittest.TestCase):
    @mock.patch.object(contract, "__file__", "/qualification/trino_client_contract.py")
    def test_packaged_runner_without_repository_reports_no_local_git_revision(self):
        self.assertIsNone(contract.git_value("rev-parse", "HEAD"))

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

    def test_remote_endpoint_mode_is_explicit_and_requires_https(self):
        self.assertEqual(contract.endpoint("https://trino.namespace.svc:8443", allow_remote=True).hostname,
                         "trino.namespace.svc")
        with self.assertRaisesRegex(argparse.ArgumentTypeError, "--allow-remote-endpoints"):
            contract.endpoint("https://trino.namespace.svc:8443")
        with self.assertRaisesRegex(argparse.ArgumentTypeError, "HTTPS"):
            contract.endpoint("http://10.0.0.5:8080", allow_remote=True)

    def test_kaveon_token_file_accepts_raw_or_security_json_and_rejects_bad_json_shape(self):
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / "token"
            path.write_text("raw-token\n", encoding="utf-8")
            self.assertEqual(contract.read_kaveon_token(path), "raw-token")
            path.write_text(json.dumps({"principals": [{"token": "jwt-token"}]}), encoding="utf-8")
            self.assertEqual(contract.read_kaveon_token(path), "jwt-token")
            path.write_text(json.dumps({"principals": []}), encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "no principal bearer token"):
                contract.read_kaveon_token(path)

    @mock.patch.object(contract, "connect")
    def test_remote_trino_client_uses_basic_auth_and_verified_ca(self, connect):
        columns = [{"name": "x", "type": "bigint",
                    "typeSignature": {"rawType": "bigint", "arguments": []}}]
        query = type("Query", (), {"columns": columns})()
        cursor = mock.MagicMock()
        cursor._query = query
        cursor.fetchall.return_value = [(1,)]
        connection = mock.MagicMock()
        connection.cursor.return_value = cursor
        connect.return_value = connection
        result = contract.run(
            contract.endpoint("https://trino.namespace.svc:8443", allow_remote=True),
            "SELECT 1", kaveon=False, trino_user="qualification",
            trino_password="secret", verify="/trino-tls/ca.crt",
        )
        self.assertEqual(result["rows"], [(1,)])
        options = connect.call_args.kwargs
        self.assertEqual(options["verify"], "/trino-tls/ca.crt")
        self.assertIsInstance(options["auth"], contract.BasicAuthentication)

    @mock.patch.object(contract, "connect")
    def test_kaveon_connection_uses_the_bootstrapped_default_catalog_and_schema(self, connect):
        cursor = mock.MagicMock()
        cursor._query = type("Query", (), {"columns": []})()
        cursor.fetchall.return_value = [(1,)]
        connection = mock.MagicMock()
        connection.cursor.return_value = cursor
        connect.return_value = connection

        contract.run(
            contract.endpoint("http://127.0.0.1:18080"), "SELECT 1", kaveon=True,
            token="jwt-token", kaveon_catalog="bench_abc", kaveon_schema="usage",
        )

        options = connect.call_args.kwargs
        self.assertEqual(options["catalog"], "bench_abc")
        self.assertEqual(options["schema"], "usage")
        self.assertIsInstance(options["auth"], contract.JWTAuthentication)

    @mock.patch.object(contract, "connect")
    def test_run_retains_the_user_visible_sql_error_message(self, connect):
        cursor = mock.MagicMock()
        cursor.execute.side_effect = contract.TrinoQueryError({
            "errorName": "COLUMN_NOT_FOUND",
            "errorCode": 47,
            "errorType": "USER_ERROR",
            "message": "Column 'absent' cannot be resolved",
        })
        connection = mock.MagicMock()
        connection.cursor.return_value = cursor
        connect.return_value = connection

        result = contract.run(
            contract.endpoint("http://127.0.0.1:18080"),
            "SELECT absent",
            kaveon=False,
        )

        self.assertEqual(result["error"], {
            "name": "COLUMN_NOT_FOUND",
            "code": 47,
            "type": "USER_ERROR",
            "message_normalized": "Column 'absent' cannot be resolved",
        })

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
    def test_run_records_builtin_client_decode_errors_and_continues_as_mismatch(self, connect):
        cursor = mock.MagicMock()
        cursor.execute.side_effect = TypeError("nested array element is not iterable")
        connection = mock.MagicMock()
        connection.cursor.return_value = cursor
        connect.return_value = connection

        result = contract.run(
            contract.endpoint("http://127.0.0.1:18080"),
            "SELECT ARRAY[ARRAY[1]]",
            kaveon=True,
        )

        self.assertEqual(result, {
            "client_decode_error": {
                "name": "TypeError",
                "message": "nested array element is not iterable",
            },
        })
        self.assertFalse(contract.results_match(result, {"columns": [], "rows": []}))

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
        self.assertEqual(
            contract.normalize_error_message("Unknown scalar function: ARRAY"),
            "Unknown scalar function: ARRAY",
            "normalization must preserve diagnostic case and content",
        )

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
        self.assertFalse(contract.expected_error_matches(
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
        self.assertFalse(contract.results_match(
            trino_error,
            {"error": {**kaveon_error["error"], "message_normalized": "invalid denominator"}},
        ))
        self.assertFalse(contract.results_match(
            trino_error,
            {"error": {**kaveon_error["error"], "message_normalized": "Division by zero"}},
        ))

    def test_nested_rows_maps_arrays_and_temporal_offsets_compare(self):
        instant = datetime.fromisoformat("2026-10-13T12:34:56.123456+05:30")
        same_instant_utc = datetime.fromisoformat("2026-10-13T07:04:56.123456+00:00")
        value = ({"a": [1, None], "b": []}, ("ready", instant))
        same = ({"b": [], "a": [1, None]}, ("ready", instant))
        changed = ({"b": [], "a": [1, 0]}, ("ready", instant))
        self.assertTrue(contract.equivalent(value, same))
        self.assertFalse(contract.equivalent(value, changed))
        self.assertEqual(instant, same_instant_utc)  # Python compares aware values by instant.
        self.assertFalse(contract.equivalent(instant, same_instant_utc))

    def test_zoned_timestamp_display_offset_survives_report_encoding(self):
        india = datetime.fromisoformat("2026-10-13T12:34:56.123456+05:30")
        utc = datetime.fromisoformat("2026-10-13T07:04:56.123456+00:00")

        self.assertEqual(
            contract.json_safe({"value": india}),
            {"value": {"temporal": "2026-10-13T12:34:56.123456+05:30"}},
        )
        self.assertNotEqual(contract.json_safe(india), contract.json_safe(utc))

    def test_trino_client_decodes_iana_zone_values_with_instant_offsets(self):
        from trino.mapper import TimestampWithTimeZoneValueMapper

        mapper = TimestampWithTimeZoneValueMapper(6)
        before = mapper.map("2024-03-10 01:30:00.000000 -08:00")
        after = mapper.map("2024-03-10 03:30:00.000000 -07:00")
        self.assertEqual(before.isoformat(), "2024-03-10T01:30:00-08:00")
        self.assertEqual(after.isoformat(), "2024-03-10T03:30:00-07:00")

    def test_trino_client_decodes_nested_decimal_wire_values_exactly(self):
        from decimal import Decimal
        from trino.mapper import RowMapperFactory

        mapper = RowMapperFactory().create([{
            "typeSignature": {
                "rawType": "array",
                "arguments": [{
                    "kind": "TYPE",
                    "value": {"rawType": "decimal", "arguments": []},
                }],
            },
        }], legacy_primitive_types=False)

        rows = mapper.map([[ ["123.4500", "-0.0001", None] ]])

        self.assertEqual(rows, [[[
            Decimal("123.4500"), Decimal("-0.0001"), None,
        ]]])
        self.assertEqual(str(rows[0][0][0]), "123.4500")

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

    def test_scrubbed_http_failure_is_a_mismatch_not_a_pass(self):
        reference = {"columns": [], "rows": []}
        failure = {"client_error": {"type": "HttpError", "status": 500}}
        self.assertFalse(contract.results_match(failure, reference))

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

    def test_report_encoding_preserves_typed_non_string_map_keys(self):
        from decimal import Decimal

        value = {Decimal("1.20"): "a", Decimal("2.00"): "b"}
        encoded = contract.json_safe(value)
        self.assertEqual(encoded, {"map_entries": [
            [{"decimal": "1.20"}, "a"],
            [{"decimal": "2.00"}, "b"],
        ]})
        self.assertEqual(json.loads(json.dumps(encoded, allow_nan=False)), encoded)

        # String-keyed maps retain their ordinary JSON object representation.
        self.assertEqual(contract.json_safe({"a": 1}), {"a": 1})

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
            "map with decimal keys",
            "nested decimal preserves exact scale",
            "REAL non-finite values",
            "VARBINARY empty and bytes",
            "timestamp with time zone offset precision",
            "IANA timestamp zone across daylight saving transition",
            "nested nullable arrays",
            "single element nested array",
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
        decimal_overflow = next(case for case in cases if case["name"] == "decimal multiplication overflow")
        self.assertEqual(decimal_overflow["expected_error"], {
            "name": "NUMERIC_VALUE_OUT_OF_RANGE",
            "code": 19,
            "type": "USER_ERROR",
            "message_normalized": "Decimal overflow",
        })


if __name__ == "__main__":
    unittest.main()
