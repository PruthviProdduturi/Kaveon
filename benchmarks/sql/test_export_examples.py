import unittest

if __package__:
    from .export_examples import OUTPUT, generated_values, render
    from .random_contract import probes
else:
    from export_examples import OUTPUT, generated_values, render
    from random_contract import probes


class FunctionReferenceTests(unittest.TestCase):
    def test_generated_values_match_separate_contracts(self):
        expected = {f"{name}({args}) -> {kind}" for (name, kind, args), *_ in probes()}
        expected.update({"uuid() -> uuid", "objectid() -> objectid"})
        self.assertEqual(set(dict(generated_values())), expected)

    def test_reference_matches_examples(self):
        self.assertTrue(OUTPUT.read_text(encoding="utf-8") == render(),
                        "Run python benchmarks/sql/export_examples.py")
