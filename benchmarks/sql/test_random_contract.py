import unittest

if __package__:
    from .random_contract import COUNT, failure_reason, valid, valid_identifier
else:
    from random_contract import COUNT, failure_reason, valid, valid_identifier


class RandomContractTests(unittest.TestCase):
    def test_integer_contract(self):
        def check(values):
            return valid({"columns": [{"type": "integer"}], "rows": [[v] for v in values]},
                         "integer", -2, 2)

        draws = [-2, 1] * (COUNT // 2)
        self.assertTrue(check(draws))
        for invalid in (None, True, 0.5, -3, 2):
            self.assertFalse(check([invalid] + draws[1:]))
        self.assertFalse(check(draws[:-1]))
        self.assertFalse(check([0] * COUNT))
        self.assertFalse(valid({"error": {}}, "integer", -2, 2))

    def test_failure_reason_reports_http_and_type_errors_without_payloads(self):
        self.assertEqual(
            failure_reason({"client_http_error": {"name": "HttpError", "status": 401}},
                           "double", 0, 1),
            "HttpError HTTP 401",
        )
        self.assertEqual(
            failure_reason({"columns": [{"type": "varchar"}], "rows": [["x"]]},
                           "double", 0, 1),
            "expected double result type, received varchar",
        )

    def test_uuid_and_objectid_contracts_check_native_types_format_and_uniqueness(self):
        uuid_values = [
            {"uuid": f"00000000-0000-4000-8000-{index:012x}"}
            for index in range(COUNT)
        ]
        objectid_values = [f"{index:014x}+/" for index in range(COUNT)]
        self.assertTrue(valid_identifier(
            {"columns": [{"type": "uuid"}], "rows": [[value] for value in uuid_values]},
            "uuid",
        ))
        self.assertTrue(valid_identifier(
            {"columns": [{"type": "ObjectId"}], "rows": [[value] for value in objectid_values]},
            "objectid",
        ))
        duplicate = {"columns": [{"type": "ObjectId"}], "rows": [[objectid_values[0]]] * COUNT}
        self.assertFalse(valid_identifier(duplicate, "objectid"))
