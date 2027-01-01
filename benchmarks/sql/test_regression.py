import unittest
from copy import deepcopy

from benchmarks.sql.regression import compare_reports


def report():
    result = {"columns": [{"name": "n", "type": "double"}], "rows": [[0.0]]}
    return {"schema_version": 1, "clients": 8, "rounds": 1, "client_version": "a",
            "total": 1, "passed": 1, "reference": {"version": "483"},
            "cases": [{"name": "probe", "round": 1, "reference_stable": True,
                       "sql": "SELECT 0.0", "reference": result, "kaveon": deepcopy(result),
                       "outcome": "exact"}]}


class RegressionTests(unittest.TestCase):
    def test_expected_extension_is_separate_from_exact_parity(self):
        before = report()
        before["passed"] = 0
        before["cases"][0].update({
            "reference": {"error": {"name": "FUNCTION_NOT_FOUND", "type": "USER_ERROR", "code": 6}},
            "kaveon": {"columns": [{"name": "probe", "type": "integer"}], "rows": [[8]]},
            "sql": "SELECT extension_probe",
            "outcome": "mismatch",
        })
        after = deepcopy(before)
        after["cases"][0]["outcome"] = "extension"
        after["cases"][0]["extension_expectation"] = {
            "expected_reference_error": {"name": "FUNCTION_NOT_FOUND", "type": "USER_ERROR", "code": 6},
            "expected_kaveon_type": "integer",
            "expected": 8,
        }
        self.assertEqual(compare_reports(before, after)["fixed"], [("probe", 1)])
        self.assertEqual(compare_reports(after, after)["regressed"], [])

    def test_signed_zero_is_a_regression(self):
        other = report()
        other["cases"][0]["kaveon"]["rows"] = [[-0.0]]
        with self.assertRaises(ValueError):
            compare_reports(report(), other)
        other["cases"][0]["outcome"] = "mismatch"
        other["passed"] = 0
        self.assertEqual(compare_reports(report(), other)["regressed"], [("probe", 1)])
        self.assertEqual(compare_reports(other, report())["fixed"], [("probe", 1)])

    def test_replacement_cannot_hide_lost_coverage(self):
        other = report()
        other["cases"][0]["sql"] = "SELECT 0"
        self.assertTrue(compare_reports(report(), other)["sql_changed"])
        other["cases"][0]["name"] = "new"
        changes = compare_reports(report(), other)
        self.assertTrue(changes["missing"])
        self.assertTrue(changes["added_exact"])

    def test_duplicate_round_and_changed_settings(self):
        other = report()
        other["clients"] = 1
        with self.assertRaises(ValueError):
            compare_reports(report(), other)
        other = report()
        other["cases"] *= 2
        other["total"] = 2
        with self.assertRaises(ValueError):
            compare_reports(report(), other)

    def test_reference_drift_is_separate_from_a_fix(self):
        other = report()
        other["cases"][0]["reference"]["rows"] = [[1.0]]
        other["cases"][0]["kaveon"]["rows"] = [[1.0]]
        self.assertTrue(compare_reports(report(), other)["reference_changed"])
