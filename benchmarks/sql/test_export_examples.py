import unittest

from export_examples import OUTPUT, render


class FunctionReferenceTests(unittest.TestCase):
    def test_reference_matches_examples(self):
        self.assertTrue(OUTPUT.read_text(encoding="utf-8") == render(),
                        "Run python benchmarks/sql/export_examples.py")
