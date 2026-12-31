"""Date32 bounds from compiled dataset context must drive the same SQL as ISO dates."""
import unittest
from unittest.mock import patch

from dlm import classes, engine
from dlm.test_question_classes import DATASET, Harness, SPEC


class Date32PeriodTests(unittest.TestCase):
    def setUp(self):
        self.enterContext(patch.dict(DATASET, dataset_name='Kaveon usage'))

    def test_current_usage_reads_one_day_in_the_dataset(self):
        spec = dict(SPEC, time={"grain": "day", "latest": "20665", "min": 20660})
        with Harness(spec=spec) as harness:
            result = engine.ask("What is current Kaveon usage?")
        self.assertEqual(result["question_class"], "vague_default")
        self.assertIn("2026-07-31", result["answer"])
        self.assertEqual(len(harness.statements), 1)
        self.assertIn("2026-07-31", harness.statements[0])
        self.assertIn("2026-08-01", harness.statements[0])

    def test_epoch_and_pre_epoch_values_and_four_digit_offsets(self):
        for offset, day in [(0, "1970-01-01"), ("-1", "1969-12-31"), ("1000", "1972-09-27")]:
            with self.subTest(offset=offset):
                self.assertEqual(classes.period_label(offset, "day"), day)
                self.assertEqual(classes.period_bounds(offset, "day")[0], day)
        self.assertEqual(classes.previous_period(0, "day"), "1969-12-31")
        self.assertEqual(classes.period_bounds("2026", "year"), ("2026-01-01", "2027-01-01"))
        self.assertEqual(classes.period_bounds("20665", "month"), ("2026-07-01", "2026-08-01"))
        self.assertEqual(classes.period_label("20665", "month"), "July 2026")
        self.assertEqual(classes.clamp_period("2026-07-31", "day", 20660, 20665), "2026-07-31")
        self.assertIsNone(classes.clamp_period("2026-08-01", "day", 20660, 20665))

    def test_comparisons_normalize_both_date32_bounds_before_slicing(self):
        spec = dict(SPEC, time={"grain": "day", "latest": 20665, "min": 20660})
        with Harness(spec=spec) as harness:
            result = engine.ask("queries run vs last month")
        self.assertEqual(result["comparison"]["period"], "July 2026")
        self.assertEqual(len(harness.statements), 1)
        self.assertIn("2026-07-01", harness.statements[0])
        self.assertEqual(engine._period_for(spec, {}, "year"), ("2026", "year"))

    def test_invalid_latest_refuses_without_querying_all_time(self):
        for value in (None, "", "2026-02-30", "2026-02", "20665.0", 9999999, "2147483647", "2026-07-31bad"):
            with self.subTest(value=value):
                spec = dict(SPEC, time={"grain": "day", "latest": value})
                with Harness(spec=spec) as harness:
                    result = engine.ask("What is current Kaveon usage?")
                self.assertEqual(result["reason"], "unanswerable")
                self.assertEqual(harness.statements, [])

    def test_iso_timestamp_keeps_its_calendar_day(self):
        self.assertEqual(classes.period_bounds("2026-07-31T23:00:00-07:00", "day"),
                         ("2026-07-31", "2026-08-01"))
