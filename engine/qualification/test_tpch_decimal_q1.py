"""Tests for the TPC-H Q1 exact DECIMAL fixture contract."""
from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).parent))

import tpch_local_differential as local


class TpchDecimalQ1Tests(unittest.TestCase):
    def test_lineitem_export_casts_only_q1_measure_columns(self):
        projection = local.tpch_projection("lineitem", q1_decimal=True)
        for name in local.Q1_DECIMAL_COLUMNS:
            self.assertIn(f'CAST("{name[2:]}" AS DECIMAL(15, 2)) AS "{name}"', projection)
        self.assertIn('"shipdate" AS "l_shipdate"', projection)
        self.assertIn('"returnflag" AS "l_returnflag"', projection)

    def test_default_fixture_keeps_original_trino_double_columns(self):
        projection = local.tpch_projection("lineitem")
        self.assertIn('"quantity" AS "l_quantity"', projection)
        self.assertNotIn("CAST(", projection)

    def test_decimal_schema_overrides_only_four_measure_fields(self):
        source = [
            {"name": "l_quantity", "type": "double"},
            {"name": "l_extendedprice", "type": "double"},
            {"name": "l_discount", "type": "double"},
            {"name": "l_tax", "type": "double"},
            {"name": "l_shipdate", "type": "date"},
        ]
        result = local.q1_decimal_logical_columns(source)
        self.assertEqual(
            {c["name"]: c["type"] for c in result},
            {
                "l_quantity": "decimal(15, 2)",
                "l_extendedprice": "decimal(15, 2)",
                "l_discount": "decimal(15, 2)",
                "l_tax": "decimal(15, 2)",
                "l_shipdate": "date",
            },
        )

    def test_decimal_schema_refuses_an_incomplete_lineitem_contract(self):
        with self.assertRaisesRegex(ValueError, "missing fields"):
            local.q1_decimal_logical_columns([{"name": "l_quantity", "type": "double"}])


if __name__ == "__main__":
    unittest.main()
