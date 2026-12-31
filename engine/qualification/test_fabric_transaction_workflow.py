import json
from pathlib import Path
import tempfile
import threading
import unittest
from types import SimpleNamespace

from fabric_transaction_workflow import _run_conflict, finalize_status, quote_identifier, run, safe_error, state_digest, verify_endpoint, verify_target


class IdentityCursor:
    def __init__(self, server, database):
        self.server = server
        self.database = database
        self.description = None

    def execute(self, sql, *params):
        self.sql = sql
        return self

    def fetchall(self):
        return [(self.server, self.database)]

    def close(self):
        pass


class IdentityConnection:
    def __init__(self, server, database):
        self.server = server
        self.database = database
        self.closed = False
        self.statements = []

    def cursor(self):
        cursor = IdentityCursor(self.server, self.database)
        original_execute = cursor.execute

        def capture(sql, *params):
            self.statements.append(sql)
            return original_execute(sql, *params)

        cursor.execute = capture
        return cursor

    def close(self):
        self.closed = True


class FabricTransactionWorkflowSafetyTests(unittest.TestCase):
    def test_competing_writer_probe_requires_revision_cas_and_one_advance(self):
        class Store:
            def __init__(self):
                self.lock = threading.Lock()
                self.row = ["race", 7, "baseline"]
                self.statements = []

        class Cursor:
            def __init__(self, connection):
                self.connection = connection
                self.rows = []
                self.rowcount = -1

            def execute(self, sql, *params):
                store = self.connection.store
                store.statements.append(sql)
                if sql.startswith("SELECT [revision], [payload]"):
                    with store.lock:
                        self.rows = [(store.row[1], store.row[2])]
                elif sql.startswith("UPDATE "):
                    store.lock.acquire()
                    self.connection.has_update_lock = True
                    payload, record_id, expected_revision = params
                    if store.row[0] == record_id and store.row[1] == expected_revision:
                        store.row[1] += 1
                        store.row[2] = payload
                        self.rowcount = 1
                    else:
                        self.rowcount = 0
                elif sql == "COMMIT TRANSACTION" or sql == "ROLLBACK TRANSACTION":
                    if self.connection.has_update_lock:
                        self.connection.has_update_lock = False
                        store.lock.release()
                elif sql.startswith("SELECT [id], [revision], [payload]"):
                    with store.lock:
                        self.rows = [tuple(store.row)]
                return self

            def fetchall(self):
                return self.rows

            def close(self):
                pass

        class Connection:
            def __init__(self, store):
                self.store = store
                self.has_update_lock = False

            def cursor(self):
                return Cursor(self)

            def close(self):
                if self.has_update_lock:
                    self.has_update_lock = False
                    self.store.lock.release()

        store = Store()
        outcome = _run_conflict(lambda: Connection(store), "[run].[target]", "race")

        self.assertTrue(outcome["one_winner"], outcome)
        self.assertEqual(outcome["committed_writers"], 1)
        self.assertEqual(outcome["initial_revision"], 7)
        self.assertEqual(outcome["final_row"][1], 8)
        self.assertIn(
            "WHERE [id] = ? AND [revision] = ?",
            next(sql for sql in store.statements if sql.startswith("UPDATE ")),
        )
        self.assertEqual(sum(1 for writer in outcome["writers"] if writer.get("cas_conflict")), 1)

    def test_identifiers_are_quoted_only_after_validation(self):
        self.assertEqual(quote_identifier("kaveon_q_123abc"), "[kaveon_q_123abc]")
        for value in ("x]; DROP SCHEMA dbo;--", "has space", "", "1starts_with_digit"):
            with self.subTest(value=value), self.assertRaises(ValueError):
                quote_identifier(value)

    def test_error_fingerprint_never_persists_connection_or_error_text(self):
        secret = "Server=private;Password=do-not-store"
        error = Exception("28000", f"connection failed: {secret}")
        fingerprint = safe_error(error)
        self.assertEqual(fingerprint, {"class": "Exception", "sqlstate": "28000"})
        self.assertNotIn(secret, json.dumps(fingerprint))

    def test_state_digest_is_stable_for_equivalent_ordered_state(self):
        rows = [["a", 1, "one"], ["b", 2, "two"]]
        self.assertEqual(state_digest(rows), state_digest(json.loads(json.dumps(rows))))
        self.assertNotEqual(state_digest(rows), state_digest([rows[1], rows[0]]))

    def test_incomplete_cleanup_cannot_produce_a_passing_receipt(self):
        receipt = {"cleanup": {"complete": False, "actions": [{"dropped": False}]}}
        failure = finalize_status(receipt, None)
        self.assertEqual(receipt["status"], "failed")
        self.assertEqual(failure["class"], "CleanupIncomplete")
        self.assertEqual(receipt["failure"], failure)

    def test_successful_receipt_requires_successful_cleanup(self):
        receipt = {"cleanup": {"complete": True, "actions": []}}
        self.assertIsNone(finalize_status(receipt, None))
        self.assertEqual(receipt["status"], "passed")

    def test_target_identity_requires_exact_expected_server_and_database(self):
        endpoint = "wh1.datawarehouse.fabric.microsoft.com"
        verify_target("tcp:WH1.datawarehouse.fabric.microsoft.com,1433", "qa", endpoint, "QA")
        with self.assertRaisesRegex(RuntimeError, "Fabric Warehouse"):
            verify_endpoint("wh1.database.windows.net", "wh1.database.windows.net")
        with self.assertRaisesRegex(RuntimeError, "server"):
            verify_endpoint("wh1.datawarehouse.fabric.microsoft.com", "wh2.datawarehouse.fabric.microsoft.com")
        with self.assertRaisesRegex(RuntimeError, "database"):
            verify_target("wh1.datawarehouse.fabric.microsoft.com", "qa", endpoint, "production")

    def test_live_writes_fail_closed_without_confirmation_before_connect(self):
        args = SimpleNamespace(
            allow_disposable_warehouse_writes=False,
            connection_env="FABRIC_DSN",
            expected_server="warehouse",
            expected_database="qa",
            output="receipt.json",
        )
        called = []
        with self.assertRaisesRegex(RuntimeError, "allow-disposable"):
            run(args, environ={"FABRIC_DSN": "secret"}, connect_factory=lambda: called.append(True))
        self.assertEqual(called, [])

    def test_missing_connection_string_fails_before_connect(self):
        args = SimpleNamespace(
            allow_disposable_warehouse_writes=True,
            connection_env="FABRIC_DSN",
            expected_server="warehouse",
            expected_database="qa",
            output="receipt.json",
        )
        called = []
        with self.assertRaisesRegex(RuntimeError, "FABRIC_DSN"):
            run(args, environ={}, connect_factory=lambda: called.append(True))
        self.assertEqual(called, [])

    def test_wrong_connected_target_stops_before_creating_schema_and_redacts_receipt(self):
        args = SimpleNamespace(
            allow_disposable_warehouse_writes=True,
            connection_env="FABRIC_DSN",
            expected_server="approved-warehouse.datawarehouse.fabric.microsoft.com",
            expected_database="qa",
            region="westus2",
            capacity="F2",
            output=None,
        )
        connection = IdentityConnection("server-property", "production")
        dsn = "Server=tcp:approved-warehouse.datawarehouse.fabric.microsoft.com,1433;Database=qa;Password=secret"
        with tempfile.TemporaryDirectory() as directory:
            args.output = str(Path(directory) / "receipt.json")
            receipt = run(args, environ={"FABRIC_DSN": dsn},
                          connect_factory=lambda: connection)
            self.assertEqual(receipt["status"], "failed")
            self.assertEqual(receipt["failure"]["class"], "RuntimeError")
            self.assertFalse(any("CREATE SCHEMA" in sql for sql in connection.statements))
            self.assertTrue(connection.closed)
            serialized = Path(args.output).read_text(encoding="utf-8")
            self.assertNotIn("Password=secret", serialized)
            self.assertNotIn("Server=tcp:", serialized)


if __name__ == "__main__":
    unittest.main()
