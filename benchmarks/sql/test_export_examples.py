import json
from pathlib import Path
import unittest

if __package__:
    from .export_examples import OUTPUT, clock_examples, generated_values, render
    from .random_contract import probes
else:
    from export_examples import OUTPUT, clock_examples, generated_values, render
    from random_contract import probes


class FunctionReferenceTests(unittest.TestCase):
    def test_clock_examples_have_schema_and_stability_probes(self):
        path = Path(__file__).parent / "fixtures" / "statement-clock.json"
        queries = {case["sql"].lower() for case in json.loads(path.read_text(encoding="utf-8"))}
        examples = dict(clock_examples())
        self.assertEqual(set(examples), {"current_date() -> date", "now() -> timestamp(3) with time zone"})
        for sql in examples.values():
            expr = sql.lower().split()[1]
            self.assertIn(f"select {expr} as probe where false", queries)
            self.assertIn(f"select {expr} = {expr} as probe", queries)
            self.assertIn(f"select typeof({expr}) as probe", queries)

    def test_generated_values_match_separate_contracts(self):
        expected = {f"{name}({args}) -> {kind}" for (name, kind, args), *_ in probes()}
        expected.update({"uuid() -> uuid", "objectid() -> objectid"})
        self.assertEqual(set(dict(generated_values())), expected)

    def test_reference_matches_examples(self):
        self.assertTrue(OUTPUT.read_text(encoding="utf-8") == render(),
                        "Run python benchmarks/sql/export_examples.py")
