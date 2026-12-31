"""A follow-up continues a conversation; it does not move the answer.

Answering one dataset's question from another is the same failure as answering
with the wrong measure, one level up — and the conversation path had a wide
way in. `_FOLLOW_UP_RE` matches "that", "those", "these", "it" and "them"
*anywhere* in a sentence, and matching was enough to pin the answer to the
previous dataset however confident the router was about this one. So, asked
after a question about COVID:

    "energy consumption by country and how it varies"

was answered from the COVID dataset. The router had scored the energy dataset
outright; a mid-sentence pronoun discarded that.

The cue is weak evidence of continuity and strong evidence of nothing. It now
decides only where the router has no competing opinion: it found nothing, or it
agrees with the conversation. A redraw stays a follow-up whatever the router
thinks, because "show that as a bar chart" is explicitly about the answer
already on screen.

Every test here drives `ask` and reads the dataset that answered. A first
version of this file recomputed the rule in a local helper instead, and passed
unchanged when the rule was reverted in `engine.py` — a test of its own
arithmetic rather than of the product.
"""

import unittest
from contextlib import ExitStack
from unittest.mock import patch

from dlm import engine


def _dataset(dataset_id, name, table, measure, dimension):
    return {
        "id": dataset_id, "dataset_name": name, "database_name": "OpenSource",
        "schema_name": "kaveon_product", "table_name": table, "date_column": None,
        "columns": [
            {"column_name": dimension, "is_dimension": True, "is_metric": False},
            {"column_name": measure, "is_dimension": False, "is_metric": True},
        ],
        "metrics": [{"name": measure, "expression": f"SUM({measure})"}],
    }


# The conversation's dataset, and the one a new question is about.
COVID = _dataset("7", "COVID-19 Global", "covid_global", "total_deaths", "country")
ENERGY = _dataset("9", "Global Energy Consumption", "energy", "energy_consumption", "country")
DATASETS = {"7": COVID, "9": ENERGY}

FRAME = {"dataset_id": "7", "metric": "total_deaths", "group_col": "country",
         "filters": [], "year": None, "relative_time": None, "top_n": None,
         "sort_asc": False}


class Harness(ExitStack):
    """`ask` over two datasets, with the router's verdict under the test's
    control — which is the whole point: what is being checked is how `ask`
    weighs a follow-up cue against the router, so the router has to be a dial.
    """

    def __init__(self, routes_to):
        super().__init__()
        self.routes_to = routes_to      # "7", "9", or None for "nothing scored"
        self.answered = []

    def __enter__(self):
        super().__enter__()

        def route(question, limit=1):
            return [{"dataset_id": self.routes_to, "score": 12.0}] if self.routes_to else []

        def answer(*args, **kwargs):
            dataset_id, ds, metric_name = args[0], args[1], args[5]
            self.answered.append(str(dataset_id))
            return {"ok": True, "dataset_id": str(dataset_id),
                    "dataset_name": ds.get("dataset_name"), "sql": "SELECT 1",
                    "columns": [metric_name], "rows": [[1]], "route": "live",
                    "chartType": "kpi", "xAxis": None, "yAxis": metric_name,
                    "title": metric_name, "filters": [], "year": None, "note": None,
                    "approx": False, "confidence": 1.0}

        self.enter_context(patch.object(engine, "ensure_tables", lambda: None))
        self.enter_context(patch.object(engine, "route", route))
        self.enter_context(patch.object(engine.datasets_svc, "get_dataset_by_id",
                                        lambda i, *a, **k: DATASETS.get(str(i))))
        self.enter_context(patch.object(engine.datasets_svc, "source_binding",
                                        lambda s: {"table_id": "t"}))
        self.enter_context(patch.object(engine, "_engine_binding", lambda ds, native=None: {
            "table_id": "t", "catalog": "OpenSource", "schema": "kaveon_product",
            "table": ds.get("table_name")}))
        self.enter_context(patch.object(
            engine, "_effective_spec",
            lambda i: engine._merge_spec(
                engine._suggest_spec(DATASETS[str(i)]["columns"], DATASETS[str(i)]["metrics"]), {})))
        self.enter_context(patch.object(engine, "_resolve_entity_filters", lambda i, q, **kw: []))
        self.enter_context(patch.object(engine, "_near_values", lambda i, t, limit=5: []))
        self.enter_context(patch.object(engine, "_indexed_values", lambda i: []))
        self.enter_context(patch.object(engine, "_dataset_year_bounds", lambda i: (2026, 2026)))
        self.enter_context(patch.object(engine, "_vocabulary_hit", lambda q: True))
        self.enter_context(patch.object(engine, "_native_catalog", lambda db: None))
        self.enter_context(patch.object(engine, "_answer_on_engine", answer))
        return self


def _answering_dataset(question, routes_to, frame=FRAME):
    with Harness(routes_to) as harness:
        result = engine.ask(question, frame=frame)
    return result.get("dataset_id"), result, harness


class AConversationKeepsItsDataset(unittest.TestCase):
    """The corpus conversation chain: each of these names nothing the router
    can score, so the frame is the only answer there is."""

    def test_a_connective_continues_the_conversation(self):
        for question in ("and by country", "also by country", "what about 2026?",
                         "instead by country"):
            with self.subTest(question=question):
                self.assertEqual(_answering_dataset(question, None)[0], "7")

    def test_a_reshaping_question_continues_it(self):
        for question in ("top 3", "lowest first"):
            with self.subTest(question=question):
                self.assertEqual(_answering_dataset(question, None)[0], "7")

    def test_a_follow_up_the_router_agrees_with_stays_put(self):
        self.assertEqual(_answering_dataset("and by country", "7")[0], "7")

    def test_a_redraw_outranks_the_router(self):
        """"show that as a bar chart" is about the answer already on screen, so
        the router's opinion of its wording is not the question."""
        self.assertEqual(_answering_dataset("show that as a bar chart", "9")[0], "7")

    def test_with_no_frame_the_router_decides(self):
        self.assertEqual(_answering_dataset("and by country", "9", frame=None)[0], "9")


class APronounDoesNotMoveTheAnswer(unittest.TestCase):
    """The defect. Each of these names the other dataset's subject and the
    router scored it; the pronoun refers to something inside the new question,
    not to the previous answer."""

    MOVED = ("energy consumption by country and how it varies",
             "energy consumption for those countries",
             "energy consumption and what drives it")

    def test_a_mid_sentence_pronoun_does_not_pin_the_old_dataset(self):
        for question in self.MOVED:
            with self.subTest(question=question):
                dataset_id, _result, harness = _answering_dataset(question, "9")
                self.assertEqual(dataset_id, "9",
                                 "a pronoun answered another dataset's question")
                # Lane-independent, and the guarantee that matters: whether the
                # question is answered or declined, the conversation's dataset
                # is never the one queried. One of these refuses -- "those
                # countries" resolves to no filter on this fixture -- and a
                # refusal against the right dataset is a correct answer.
                self.assertNotIn("7", harness.answered,
                                 "a statement ran against the previous dataset")

    def test_a_leading_connective_does_not_either(self):
        """"now show energy consumption" is a new subject, not a continuation,
        and the router is the thing that can tell."""
        self.assertEqual(_answering_dataset("now energy consumption by country", "9")[0], "9")

    def test_the_cue_really_matches_these_questions(self):
        """Teeth: every case above is only meaningful because the follow-up cue
        fires on it. If the regex stopped matching, they would pass for the
        wrong reason and the rule would be untested."""
        for question in self.MOVED + ("now energy consumption by country",):
            with self.subTest(question=question):
                self.assertTrue(engine._FOLLOW_UP_RE.search(question),
                                "this question no longer exercises the cue")

    def test_a_question_with_no_cue_was_never_affected(self):
        self.assertEqual(_answering_dataset("energy consumption by country", "9")[0], "9")


if __name__ == "__main__":
    unittest.main()
