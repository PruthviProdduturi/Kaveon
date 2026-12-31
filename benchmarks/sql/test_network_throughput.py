import unittest
from unittest.mock import patch

if __package__:
    from . import network_throughput as bench
else:
    import network_throughput as bench


class NetworkThroughputTests(unittest.TestCase):
    @staticmethod
    def query(endpoint, sql, *, kaveon):
        return {"columns": ["probe"], "rows": [[128 if "1,128)" in sql else 10000]]}

    def test_batches_alternate_and_check_all_clients(self):
        def batch(endpoint, queries, clients, *, kaveon):
            self.assertEqual(len(queries), 4 * clients)
            return [self.query(endpoint, q["sql"], kaveon=kaveon) for q in queries]

        with (patch.object(bench.compare, "run_query", self.query),
              patch.object(bench.compare, "run_batch", side_effect=batch) as calls,
              patch.object(bench.time, "perf_counter", side_effect=range(96))):
            cases = bench.measure("a", "b")
        self.assertEqual([call.args[0] for call in calls.call_args_list[:4]], ["a", "b", "b", "a"])
        self.assertEqual([case["median"]["candidate"] for case in cases], [4, 32, 4, 32])

    def test_reject_partial_batch(self):
        with (patch.object(bench.compare, "run_query", self.query),
              patch.object(bench.compare, "run_batch", return_value=[]),
              self.assertRaisesRegex(ValueError, "Incorrect batch")):
            bench.measure("a", "b")
