import unittest
from unittest.mock import patch

if __package__:
    from . import map_latency
else:
    import map_latency


class MapLatencyTests(unittest.TestCase):
    @staticmethod
    def query(origin, sql, *, kaveon):
        return {"columns": ["probe"], "rows": [[128]]}

    def test_first_sample_excluded_from_median(self):
        clock = [value for i in range(14) for value in (0, 100000000 if i < 2 else i * 1000000)]
        with (patch.object(map_latency, "workload", return_value=[("f", 128, "expr")]),
              patch.object(map_latency.compare, "run_query", self.query),
              patch.object(map_latency.time, "perf_counter_ns", side_effect=clock)):
            report = map_latency.measure(None, None)["f 128"]
        self.assertEqual(report["median_after_first_ms"], {"kaveon": 7.5, "reference": 7.5})
        self.assertEqual(len(report["samples_ms"]["reference"]), 7)

    def test_matching_counts_do_not_hide_wrong_map(self):
        def mismatch(origin, sql, *, kaveon):
            if "cardinality" not in sql and kaveon:
                return {"columns": ["probe"], "rows": [[999]]}
            return self.query(origin, sql, kaveon=kaveon)

        with (patch.object(map_latency.compare, "run_query", mismatch),
              self.assertRaisesRegex(ValueError, "Full map")):
            map_latency.measure(None, None)
