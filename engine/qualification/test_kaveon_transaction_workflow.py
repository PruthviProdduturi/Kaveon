"""Local contract tests for the Kaveon transaction receipt producer."""

from __future__ import annotations

import copy
import threading
import unittest
from unittest.mock import Mock

import requests

from kaveon_transaction_workflow import KaveonClient, _record_matches, run_workflow


class FakeResponse:
    def __init__(self, status=200, body=None):
        self.status_code = status
        self.body = body
        self.content = b"" if body is None else b"{}"

    def raise_for_status(self):
        if self.status_code >= 400:
            error = requests.HTTPError(str(self.status_code))
            error.response = self
            raise error

    def json(self):
        return self.body


class FakeSession:
    def __init__(self, response):
        self.response = response
        self.headers = {}
        self.calls = []
        self.verify = True

    def post(self, url, **kwargs):
        self.calls.append(("POST", url, kwargs))
        return self.response

    def get(self, url, **kwargs):
        self.calls.append(("GET", url, kwargs))
        return self.response


class MemoryKaveon:
    """Model only the transaction invariants used by run_workflow."""

    def __init__(self):
        self.records = {}
        self.transactions = {}
        self.active_transactions = set()
        self.lock = threading.Lock()
        self.sequence = 0

    def begin(self):
        self.sequence += 1
        tx = str(self.sequence)
        self.transactions[tx] = []
        self.active_transactions.add(tx)
        return tx

    def insert(self, tx, record_id, document):
        self.transactions[tx].append(("insert", record_id, 0, copy.deepcopy(document)))

    def update(self, tx, record_id, revision, document):
        self.transactions[tx].append(("update", record_id, revision, copy.deepcopy(document)))

    def delete(self, tx, record_id, revision):
        self.transactions[tx].append(("delete", record_id, revision, None))

    def rollback(self, tx):
        self.transactions.pop(tx, None)
        self.active_transactions.discard(tx)

    def commit(self, tx):
        with self.lock:
            changes = self.transactions.pop(tx)
            for kind, record_id, revision, document in changes:
                current = self.records.get(record_id)
                if kind == "insert" and current is None:
                    continue
                if kind == "insert" and current is not None:
                    self.active_transactions.discard(tx)
                    return "conflict"
                if kind != "insert" and (current is None or current["revision"] != revision):
                    self.active_transactions.discard(tx)
                    return "conflict"
            for kind, record_id, revision, document in changes:
                current = self.records.get(record_id)
                if kind == "insert":
                    self.records[record_id] = {"id": record_id, "revision": 1, "document": document}
                elif kind == "update":
                    self.records[record_id] = {"id": record_id, "revision": revision + 1, "document": document}
                else:
                    self.records.pop(record_id, None)
        self.active_transactions.discard(tx)
        return "committed"

    def point(self, record_id):
        with self.lock:
            return copy.deepcopy(self.records.get(record_id))

    def cleanup(self):
        for tx in list(self.active_transactions):
            self.rollback(tx)
        return True


class KaveonTransactionWorkflowTests(unittest.TestCase):
    def test_sql_client_sends_authenticated_transaction_request(self):
        session = FakeSession(FakeResponse(body={"transaction_id": "tx-1"}))
        client = KaveonClient("https://engine.example/", "secret", session=session)
        self.assertEqual(client.begin(), "tx-1")
        self.assertEqual(session.headers["Authorization"], "Bearer secret")
        self.assertEqual(session.calls[0][1], "https://engine.example/v1/transaction/sql")
        self.assertEqual(session.calls[0][2]["json"], {"sql": "BEGIN"})
        self.assertIn("tx-1", client.active_transactions)

    def test_commit_409_is_a_revision_conflict_not_a_pass(self):
        session = FakeSession(FakeResponse(status=409, body={"error": "transaction conflict"}))
        client = KaveonClient("https://engine.example", "secret", session=session)
        client.active_transactions.add("tx-1")
        self.assertEqual(client.commit("tx-1"), "conflict")
        self.assertNotIn("tx-1", client.active_transactions)

    def test_point_read_uses_bounded_encoded_path_and_maps_only_404_to_absent(self):
        session = FakeSession(FakeResponse(status=404, body={"error": "not found"}))
        client = KaveonClient("https://engine.example", "secret", session=session)
        self.assertIsNone(client.point("dataset/with space"))
        self.assertEqual(
            session.calls[0][1],
            "https://engine.example/v1/product/dataset/dataset%2Fwith%20space",
        )

    def test_record_comparison_requires_exact_identity_revision_and_document(self):
        value = {"id": "a", "revision": 2, "document": {"v": 3}}
        self.assertTrue(_record_matches(value, "a", 2, {"v": 3}))
        self.assertFalse(_record_matches(value, "a", 1, {"v": 3}))
        self.assertFalse(_record_matches(value, "a", 2, {"v": 4}))

    def test_workflow_emits_all_four_shared_invariants_and_removes_fixture_rows(self):
        client = MemoryKaveon()
        receipt = run_workflow(client, "123456789abc", image={"immutable_image_id": "sha256:test"})
        self.assertEqual(receipt["status"], "passed", receipt)
        self.assertTrue(receipt["results"]["rollback_visibility"]["passed"])
        self.assertTrue(receipt["results"]["commit_visibility"]["passed"])
        self.assertTrue(receipt["results"]["competing_revision_cas"]["passed"])
        self.assertTrue(receipt["cleanup"]["passed"])
        self.assertEqual(client.records, {})
        self.assertEqual(client.active_transactions, set())


if __name__ == "__main__":
    unittest.main()
