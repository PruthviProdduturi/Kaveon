import threading
import unittest
from types import SimpleNamespace
from unittest.mock import patch

from database import connectors, pool


class RegisteredSourceCancellationTests(unittest.TestCase):
    def test_connector_uses_cancellable_pool_path_when_event_is_supplied(self):
        cancel_event = threading.Event()
        expected = {"columns": ["n"], "rows": [[1]], "row_count": 1}
        with patch.object(pool, "execute_query_cancellable", return_value=expected) as execute:
            result = connectors.execute_registered_source(
                "SELECT 1", "warehouse", cancel_event=cancel_event,
                max_rows=10, actor="alice@example.com", role="Analyst",
            )

        self.assertIs(result, expected)
        execute.assert_called_once_with(
            "SELECT 1", "warehouse", params=None, cancel_event=cancel_event,
            max_rows=10, actor="alice@example.com", role="Analyst",
        )

    def test_connector_keeps_normal_pool_path_without_cancel_event(self):
        expected = {"columns": ["n"], "rows": [[1]], "row_count": 1}
        with patch.object(pool, "execute_query", return_value=expected) as execute, \
                patch.object(pool, "execute_query_cancellable") as cancellable:
            result = connectors.execute_registered_source(
                "SELECT 1", "warehouse", timeout_seconds=3,
                max_rows=10, actor="alice@example.com", role="Analyst",
            )

        self.assertIs(result, expected)
        execute.assert_called_once_with(
            "SELECT 1", "warehouse", params=None, timeout_seconds=3,
            max_rows=10, actor="alice@example.com", role="Analyst",
        )
        cancellable.assert_not_called()


class DriverCancellationWatcherTests(unittest.TestCase):
    def test_cancel_callback_runs_while_query_is_active(self):
        event = threading.Event()
        cancelled = threading.Event()
        with pool._cancel_on_event(event, cancelled.set):
            event.set()
            self.assertTrue(cancelled.wait(1))

    def test_normal_completion_does_not_cancel_the_connection(self):
        event = threading.Event()
        cancelled = threading.Event()
        with pool._cancel_on_event(event, cancelled.set):
            pass
        self.assertFalse(cancelled.is_set())

    def test_pre_cancelled_query_does_not_enter_the_driver(self):
        event = threading.Event()
        cancelled = threading.Event()
        event.set()
        with self.assertRaisesRegex(RuntimeError, "Query cancelled"):
            with pool._cancel_on_event(event, cancelled.set):
                self.fail("pre-cancelled query entered its driver")
        self.assertFalse(cancelled.is_set())

    def test_odbc_and_postgres_driver_paths_cancel_only_the_active_query(self):
        class Cursor:
            description = None
            rowcount = 0

            def __init__(self, block):
                self.started = threading.Event()
                self.release = threading.Event()
                self.cancelled = threading.Event()
                if not block:
                    self.release.set()

            def execute(self, *_args):
                self.started.set()
                if not self.release.wait(2):
                    raise RuntimeError("query did not finish")
                if self.cancelled.is_set():
                    raise RuntimeError("driver cancelled")

            def cancel(self):
                self.cancelled.set()
                self.release.set()

            def close(self):
                pass

        class Connection:
            def __init__(self, cursor):
                self._cursor = cursor

            def cursor(self):
                return self._cursor

            def cancel(self):
                self._cursor.cancel()

            def commit(self):
                pass

        for adapter in (pool.FabricSQLConnection, pool.PostgreSQLConnection):
            with self.subTest(adapter=adapter.__name__):
                cursor = Cursor(block=True)
                connection = Connection(cursor)
                source = (
                    adapter("unused", "sample")
                    if adapter is pool.FabricSQLConnection
                    else adapter("unused", 5432, "sample")
                )
                source.connection = connection
                cancel_event = threading.Event()
                failure = []

                def execute():
                    try:
                        source.execute_query_cancellable(
                            "SELECT 1", cancel_event=cancel_event,
                        )
                    except Exception as error:
                        failure.append(error)

                worker = threading.Thread(target=execute)
                worker.start()
                self.assertTrue(cursor.started.wait(1))
                cancel_event.set()
                worker.join(2)
                self.assertFalse(worker.is_alive())
                self.assertTrue(cursor.cancelled.is_set())
                self.assertEqual(len(failure), 1)
                self.assertRegex(str(failure[0]), "driver cancelled")

                completed_cursor = Cursor(block=False)
                source.connection = Connection(completed_cursor)
                result = source.execute_query_cancellable(
                    "SELECT 1", cancel_event=threading.Event(),
                )
                self.assertEqual(result["row_count"], 0)
                self.assertFalse(completed_cursor.cancelled.is_set())

    def test_waiting_for_a_full_connection_pool_is_cancellable(self):
        source_pool = pool.ConnectionPool("unused", "sample", pool_size=1)
        source_pool.all_connections.append(SimpleNamespace(in_use=True))
        cancel_event = threading.Event()
        outcome = []

        def wait_for_connection():
            try:
                source_pool.get_connection(cancel_event=cancel_event)
            except Exception as error:
                outcome.append(error)

        waiter = threading.Thread(target=wait_for_connection)
        waiter.start()
        cancel_event.set()
        waiter.join(1)
        self.assertFalse(waiter.is_alive())
        self.assertEqual(len(outcome), 1)
        self.assertRegex(str(outcome[0]), "Query cancelled")

    def test_mysql_compatible_adapter_issues_kill_query_on_a_side_connection(self):
        class Cursor:
            description = None
            rowcount = 0

            def __init__(self):
                self.started = threading.Event()
                self.release = threading.Event()
                self.cancelled = threading.Event()

            def execute(self, *_args):
                self.started.set()
                if not self.release.wait(2):
                    raise RuntimeError("query did not finish")
                if self.cancelled.is_set():
                    raise RuntimeError("driver cancelled")

            def close(self):
                pass

        class ActiveConnection:
            def __init__(self, cursor):
                self._cursor = cursor

            def thread_id(self):
                return 12345

            def cursor(self):
                return self._cursor

            def commit(self):
                pass

        cursor = Cursor()
        active = ActiveConnection(cursor)
        killed_sql = []

        class KillCursor:
            def execute(self, statement):
                killed_sql.append(statement)
                cursor.cancelled.set()
                cursor.release.set()

            def close(self):
                pass

        killer = SimpleNamespace(
            cursor=lambda: KillCursor(), close=lambda: None,
        )
        fake_pymysql = SimpleNamespace(
            connect=lambda **_kwargs: killer,
            cursors=SimpleNamespace(Cursor=object),
        )
        source = pool.MySQLConnection("source", 3306, "sample", "reader", "secret")
        source.connection = active
        source._active_user = "reader"
        source._active_password = "secret"
        cancel_event = threading.Event()
        failure = []

        def execute():
            try:
                source.execute_query_cancellable("SELECT SLEEP(10)", cancel_event=cancel_event)
            except Exception as error:
                failure.append(error)

        with patch.dict("sys.modules", {"pymysql": fake_pymysql}):
            worker = threading.Thread(target=execute)
            worker.start()
            self.assertTrue(cursor.started.wait(1))
            cancel_event.set()
            worker.join(2)

        self.assertFalse(worker.is_alive())
        self.assertEqual(killed_sql, ["KILL QUERY 12345"])
        self.assertEqual(len(failure), 1)
        self.assertRegex(str(failure[0]), "driver cancelled")
