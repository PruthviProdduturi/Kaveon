import unittest

try:
    from .distributed_504m import compare_volume_file_manifests, validate_volume_table_directory
except ImportError:
    from distributed_504m import compare_volume_file_manifests, validate_volume_table_directory


class Reusable504mVolumeTests(unittest.TestCase):
    def test_accepts_normalized_relative_table_paths(self):
        self.assertEqual(
            validate_volume_table_directory("dist504m_ab12/events"),
            "dist504m_ab12/events",
        )

    def test_rejects_absolute_or_traversing_table_paths(self):
        for value in ("/events", "../events", "data/../events", "data//events", "data\\events"):
            with self.subTest(value=value), self.assertRaises(ValueError):
                validate_volume_table_directory(value)

    def test_requires_exact_file_hash_manifest(self):
        expected = {"_delta_log/000.json": "a", "events-0.parquet": "b"}
        compare_volume_file_manifests(expected, dict(expected))
        for actual in (
            {"_delta_log/000.json": "a"},
            {**expected, "unexpected.parquet": "c"},
            {"_delta_log/000.json": "a", "events-0.parquet": "changed"},
        ):
            with self.subTest(actual=actual), self.assertRaises(RuntimeError):
                compare_volume_file_manifests(expected, actual)


if __name__ == "__main__":
    unittest.main()
