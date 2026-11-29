"""Which measure a dataset is about, decided from its statistics.

A question that names no measure still has to be answered by one. Which one was
decided by position -- `default: index == 0` -- and for an Engine-onboarded
dataset that is always `Rows`, because `engine_datasets.py` prepends `COUNT(*)`
ahead of every derived measure. So "what is the total" over a table of cases
and deaths answered with the number of rows in the table.

Position carries no information about subject matter. The Engine's record
carries plenty, and these are the four facts that decide it instead:

* coverage -- `null_count` against `rows`
* fact versus attribute -- a measure with a dimension's cardinality is that
  dimension's attribute, repeated down the rows, not a fact about the row
* the row count describes the table, not its subject
* additivity -- an additive measure answers more shapes

And the ending that matters as much as the ranking: when the statistics do not
separate the candidates, there is no headline. A tie is not a coin flip here
any more than it is in the router, so nothing is crowned and the ask path asks.
"""

import unittest

from dlm import curation, engine


def _dimension(name, data_type="varchar"):
    return {"column_name": name, "data_type": data_type, "is_dimension": True}


def _column(name, data_type="bigint"):
    return {"column_name": name, "data_type": data_type, "is_dimension": False}


def _sum(name):
    return {"name": name, "expression": f"SUM({name})"}


ROWS = {"name": "Rows", "expression": "COUNT(*)", "metric_type": "count"}


def _headline(columns, metrics, column_facts, rows):
    """The headline measure as a dataset would carry it: derived, then merged,
    which is the only place `default_metric` is resolved from the flag."""
    facts = curation.TableFacts(rows=rows, columns=column_facts)
    spec = curation.derive(columns, metrics, facts, engine=True,
                           synonyms=engine._synonyms_for)
    return engine._merge_spec(spec, {}).get("default_metric"), spec


class TheRowCountIsNotTheSubject(unittest.TestCase):
    """`COUNT(*)` is a fact about the table. Every Engine dataset carries it
    first, so position made it the answer to every vague question."""

    COLUMNS = [_dimension("country"), _column("total_cases"), _column("new_cases")]
    METRICS = [ROWS, _sum("total_cases"), _sum("new_cases")]
    FACTS = {
        "country": {"data_type": "varchar", "distinct": 200, "null_count": 0},
        "total_cases": {"data_type": "bigint", "distinct": 180_000, "null_count": 0},
        "new_cases": {"data_type": "bigint", "distinct": 40_000, "null_count": 260_000},
    }

    def test_a_measure_of_the_subject_wins_over_the_row_count(self):
        headline, _ = _headline(self.COLUMNS, self.METRICS, self.FACTS, 400_000)
        self.assertEqual(headline, "total_cases")

    def test_the_row_count_is_first_in_the_list_it_lost(self):
        """Teeth: the test above only means something because `Rows` is the
        metric position would have chosen."""
        self.assertEqual((self.METRICS[0].get("name")), "Rows")

    def test_the_row_count_is_still_available_as_a_measure(self):
        _headline_name, spec = _headline(self.COLUMNS, self.METRICS, self.FACTS, 400_000)
        self.assertIn("Rows", spec["metrics"])
        self.assertFalse(spec["metrics"]["Rows"]["default"])


class CoverageDecides(unittest.TestCase):
    def test_a_measure_most_rows_carry_beats_one_they_do_not(self):
        headline, _ = _headline(
            [_dimension("region"), _column("revenue"), _column("refund")],
            [_sum("refund"), _sum("revenue")],
            {"region": {"data_type": "varchar", "distinct": 6, "null_count": 0},
             "refund": {"data_type": "bigint", "distinct": 4_000, "null_count": 95_000},
             "revenue": {"data_type": "bigint", "distinct": 90_000, "null_count": 0}},
            100_000)
        self.assertEqual(headline, "revenue")

    def test_the_sparse_measure_is_listed_first_so_position_would_have_lost(self):
        """`refund` is declared first and is the sparse one: the statistics have
        to overrule the order, not agree with it."""
        headline, spec = _headline(
            [_dimension("region"), _column("refund"), _column("revenue")],
            [_sum("refund"), _sum("revenue")],
            {"region": {"data_type": "varchar", "distinct": 6, "null_count": 0},
             "refund": {"data_type": "bigint", "distinct": 4_000, "null_count": 95_000},
             "revenue": {"data_type": "bigint", "distinct": 90_000, "null_count": 0}},
            100_000)
        self.assertEqual(headline, "revenue")
        self.assertEqual(next(iter(spec["metrics"])), "refund")


class AnAttributeIsNotAFact(unittest.TestCase):
    """`population` has one value per country, so it carries a country's
    cardinality rather than a row's. Summed across a date range it produces a
    number that means nothing, so it must never be what a dataset answers by
    default."""

    def test_a_dimensions_attribute_never_becomes_the_headline(self):
        headline, _ = _headline(
            [_dimension("country"), _column("population"), _column("total_cases")],
            [_sum("population"), _sum("total_cases")],
            {"country": {"data_type": "varchar", "distinct": 200, "null_count": 0},
             "population": {"data_type": "bigint", "distinct": 200, "null_count": 0},
             "total_cases": {"data_type": "bigint", "distinct": 180_000, "null_count": 0}},
            400_000)
        self.assertEqual(headline, "total_cases")

    def test_a_measure_with_few_values_but_no_matching_dimension_is_not_demoted(self):
        """The rule is a match against a dimension's cardinality, not "few
        distinct values" — a low-cardinality measure over a table with no
        dimension that shape is still a fact about the row."""
        headline, _ = _headline(
            [_dimension("country"), _column("severity")],
            [_sum("severity")],
            {"country": {"data_type": "varchar", "distinct": 200, "null_count": 0},
             "severity": {"data_type": "bigint", "distinct": 5, "null_count": 0}},
            400_000)
        self.assertEqual(headline, "severity")

    def test_a_constant_column_is_never_the_headline(self):
        headline, _ = _headline(
            [_dimension("region"), _column("flag"), _column("revenue")],
            [_sum("flag"), _sum("revenue")],
            {"region": {"data_type": "varchar", "distinct": 6, "null_count": 0},
             "flag": {"data_type": "bigint", "distinct": 1, "null_count": 0},
             "revenue": {"data_type": "bigint", "distinct": 90_000, "null_count": 0}},
            100_000)
        self.assertEqual(headline, "revenue")


class AdditivityBreaksWhatCoverageCannot(unittest.TestCase):
    def test_a_sum_beats_a_distinct_count_of_equal_coverage(self):
        """A distinct count answers fewer shapes than a sum: it cannot be
        totalled across a breakdown."""
        headline, _ = _headline(
            [_dimension("country"), _column("orders")],
            [{"name": "Countries", "expression": "COUNT(DISTINCT country)"}, _sum("orders")],
            {"country": {"data_type": "varchar", "distinct": 200, "null_count": 0},
             "orders": {"data_type": "bigint", "distinct": 50_000, "null_count": 0}},
            100_000)
        self.assertEqual(headline, "orders")


class WhatTheStatisticsDoNotSeparateIsNotChosen(unittest.TestCase):
    """The ending. Two measures the record cannot tell apart leave the dataset
    without a headline, rather than one of them winning on declaration order."""

    TIE = (
        [_dimension("region"), _column("deaths_reported"), _column("deaths_confirmed")],
        [_sum("deaths_reported"), _sum("deaths_confirmed")],
        {"region": {"data_type": "varchar", "distinct": 6, "null_count": 0},
         "deaths_reported": {"data_type": "bigint", "distinct": 5_000, "null_count": 0},
         "deaths_confirmed": {"data_type": "bigint", "distinct": 5_000, "null_count": 0}},
        100_000,
    )

    def test_a_tie_leaves_no_headline(self):
        headline, _ = _headline(*self.TIE)
        self.assertIsNone(headline)

    def test_the_tie_is_reported_rather_than_silently_unset(self):
        columns, metrics, column_facts, rows = self.TIE
        _headline_name, spec = _headline(*self.TIE)
        name, evidence = curation.headline_measure(
            spec["metrics"], spec["dimensions"],
            curation.TableFacts(rows=rows, columns=column_facts),
            {(m["name"]): m["expression"] for m in metrics})
        self.assertIsNone(name)
        self.assertIn("do not choose", evidence.get("reason", ""))

    def test_a_table_with_nothing_but_a_row_count_has_no_subject_measure(self):
        headline, _ = _headline([_dimension("country")], [ROWS],
                                {"country": {"data_type": "varchar", "distinct": 200,
                                             "null_count": 0}}, 100_000)
        self.assertIsNone(headline)

    def test_the_merge_invents_no_default_of_its_own(self):
        """`_merge_spec` used to fall back to the first metric, which put the
        arbitrary answer back after the derivation had removed it."""
        merged = engine._merge_spec(
            {"metrics": {"a": {"display_name": "a"}, "b": {"display_name": "b"}},
             "dimensions": {}}, {})
        self.assertIsNone(merged["default_metric"])

    def test_a_curated_default_still_wins(self):
        """A person saying which measure is the headline outranks any
        statistic, and is the documented way to settle a tie."""
        merged = engine._merge_spec(
            {"metrics": {"a": {"display_name": "a"}, "b": {"display_name": "b"}},
             "dimensions": {}}, {"default_metric": "b"})
        self.assertEqual(merged["default_metric"], "b")


class TheHeadlineCarriesItsEvidence(unittest.TestCase):
    def test_the_chosen_measure_records_what_chose_it(self):
        """Every derived element in this spec carries its provenance; a choice
        between measures is no different."""
        _headline_name, spec = _headline(
            [_dimension("country"), _column("total_cases")],
            [ROWS, _sum("total_cases")],
            {"country": {"data_type": "varchar", "distinct": 200, "null_count": 0},
             "total_cases": {"data_type": "bigint", "distinct": 180_000, "null_count": 0}},
            400_000)
        evidence = spec["metrics"]["total_cases"]["default_evidence"]
        self.assertEqual(evidence["source"], "engine_statistics")
        self.assertIn("rows", evidence["reason"])
        self.assertIn("null_count", evidence["basis"])

    def test_no_expression_is_published_into_the_spec(self):
        """The ranking needs each metric's expression and is handed it
        separately. An earlier version smuggled it into the spec entry and
        deleted it afterwards, which both risked publishing a stray key and
        left the function quietly wrong when called on a derived spec."""
        _headline_name, spec = _headline(
            [_dimension("country"), _column("total_cases")],
            [ROWS, _sum("total_cases")],
            {"country": {"data_type": "varchar", "distinct": 200, "null_count": 0},
             "total_cases": {"data_type": "bigint", "distinct": 180_000, "null_count": 0}},
            400_000)
        for name, entry in spec["metrics"].items():
            self.assertNotIn("expression", entry, f"{name} leaked its expression")


if __name__ == "__main__":
    unittest.main()
