import os
from pathlib import Path
import tempfile
import unittest

from engine.qualification.page_cache_control import inspect


@unittest.skipUnless(os.name == "posix" and hasattr(os, "posix_fadvise"), "requires Linux POSIX_FADV_DONTNEED")
class PageCacheControlTests(unittest.TestCase):
    def test_reports_scoped_file_cache_eviction(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "fixture.parquet"
            payload = bytes(range(256)) * 4096 + b"unaligned-tail"
            with path.open("wb") as file:
                file.write(payload)
                file.flush()
                os.fsync(file.fileno())
            # Read the complete fixture to establish a resident baseline.
            with path.open("rb") as file:
                while file.read(1024 * 1024):
                    pass

            result = inspect(Path(directory), evict=True)

            self.assertEqual(result["files"], 1)
            self.assertEqual(result["bytes"], len(payload))
            self.assertGreaterEqual(result["cacheable_bytes"], result["bytes"])
            self.assertLessEqual(result["resident_before_fraction"], 1.0)
            self.assertTrue(result["eviction_requested"])
            self.assertLessEqual(result["resident_after_fraction"], 0.01)

    def test_refuses_empty_volume(self):
        with tempfile.TemporaryDirectory() as directory:
            with self.assertRaisesRegex(RuntimeError, "No data files"):
                inspect(Path(directory), evict=True)


if __name__ == "__main__":
    unittest.main()
