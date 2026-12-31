"""Registered-source query cache boundaries.

The synchronous Studio result cache is process-wide. Its keys therefore need
the current caller, source definition, and source result bound, and a hit must
revalidate the source before it can bypass the connector execution path.
"""

import sys
import unittest
from types import SimpleNamespace
from unittest.mock import patch

if "pyodbc" not in sys.modules:
    sys.modules["pyodbc"] = SimpleNamespace(Error=Exception)

from fastapi import HTTPException, Response

from middleware.auth import UserContext
from models.sql import SqlExecuteBody
from routers import sql


class RegisteredSourceCacheAuthorityTests(unittest.TestCase):
    def setUp(self):
        sql._QUERY_CACHE.clear()

    def tearDown(self):
        sql._QUERY_CACHE.clear()

    @staticmethod
    def _source(endpoint="Server=one;Database=warehouse;", source_id="17"):
        return {
            "id": source_id,
            "type": "fabric_sql",
            "database_name": "warehouse",
            "connection_string": endpoint,
        }

    def _execute(self, actor, *, role="Analyst", row_limit=100, source=True):
        body = SqlExecuteBody(
            sql_text="SELECT region, SUM(actions) AS actions FROM events GROUP BY region",
            database="warehouse",
            source="dashboard-chart",
            row_limit=row_limit,
            use_cache=True,
        )
        context = UserContext(actor, role)
        result = {
            "columns": ["region", "actions"],
            "rows": [[actor, row_limit]],
            "row_count": 1,
            "truncated": False,
        }
        with patch.object(sql, "_engine_source_for_catalog", return_value=None), \
             patch.object(sql.settings, "KAVEON_ENTRA_APP_ROLES", False), \
             patch.object(sql.pool, "_resolve_data_source",
                          return_value=self._source() if source else None) as resolve, \
             patch.object(sql, "execute_registered_source", return_value=result) as execute, \
             patch.object(sql.history_svc, "create_history"), \
             patch.object(sql.sql_execute_limiter, "check"):
            answer = sql.execute_sql(body, Response(), context)
        return answer, resolve, execute

    def test_cache_hit_is_scoped_to_the_authenticated_caller(self):
        first, _, first_execute = self._execute("alice@example.com")
        second, _, second_execute = self._execute("bob@example.com")
        self.assertFalse(first["from_cache"])
        self.assertFalse(second["from_cache"])
        first_execute.assert_called_once()
        second_execute.assert_called_once()
        self.assertEqual(first["rows"], [["alice@example.com", 100]])
        self.assertEqual(second["rows"], [["bob@example.com", 100]])

    def test_cache_hit_revalidates_that_the_source_is_still_registered(self):
        first, _, execute = self._execute("alice@example.com")
        self.assertFalse(first["from_cache"])
        execute.assert_called_once()

        with self.assertRaises(HTTPException) as error:
            self._execute("alice@example.com", source=False)
        self.assertEqual(error.exception.status_code, 400)

    def test_source_endpoint_or_credential_rotation_misses_the_old_cache_entry(self):
        first, _, _ = self._execute("alice@example.com")
        self.assertFalse(first["from_cache"])

        body = SqlExecuteBody(
            sql_text="SELECT region, SUM(actions) AS actions FROM events GROUP BY region",
            database="warehouse", source="dashboard-chart", row_limit=100, use_cache=True,
        )
        changed_source = self._source(endpoint="Server=two;Database=warehouse;")
        with patch.object(sql, "_engine_source_for_catalog", return_value=None), \
             patch.object(sql.settings, "KAVEON_ENTRA_APP_ROLES", False), \
             patch.object(sql.pool, "_resolve_data_source", return_value=changed_source), \
             patch.object(sql, "execute_registered_source", return_value={
                 "columns": ["region", "actions"], "rows": [["new", 2]],
                 "row_count": 1, "truncated": False,
             }) as execute, \
             patch.object(sql.history_svc, "create_history"), \
             patch.object(sql.sql_execute_limiter, "check"):
            answer = sql.execute_sql(body, Response(), UserContext("alice@example.com", "Analyst"))
        self.assertFalse(answer["from_cache"])
        execute.assert_called_once()

    def test_result_bound_is_part_of_the_cache_key(self):
        first, _, _ = self._execute("alice@example.com", row_limit=1)
        second, _, second_execute = self._execute("alice@example.com", row_limit=2)
        self.assertFalse(first["from_cache"])
        self.assertFalse(second["from_cache"])
        second_execute.assert_called_once()


class EngineResultCacheAuthorityTests(unittest.TestCase):
    def setUp(self):
        sql._QUERY_CACHE.clear()

    def tearDown(self):
        sql._QUERY_CACHE.clear()

    def _execute(self, actor, *, row_limit=100, schema="public", source_id="catalog-1"):
        body = SqlExecuteBody(
            sql_text="SELECT region, SUM(actions) AS actions FROM events GROUP BY region",
            database="OpenSource", dataset_id=7, source="dashboard-chart",
            row_limit=row_limit, use_cache=True,
        )
        context = UserContext(actor, "Analyst")
        source = {"id": source_id, "engine_catalog": "OpenSource"}
        dataset = {"database_name": "OpenSource", "schema_name": schema}
        result = {
            "id": "query-1", "elapsed_ms": 12,
            "columns": [{"name": "region"}, {"name": "actions"}],
            "data": [[actor, 1]],
        }
        with patch.object(sql, "_assert_engine_execute_permission"), \
             patch.object(sql.settings, "KAVEON_ENTRA_APP_ROLES", False), \
             patch.object(sql, "assert_read_only"), \
             patch.object(sql, "assert_no_platform_tables"), \
             patch.object(sql.sql_execute_limiter, "check"), \
             patch.object(sql, "_engine_source_for_catalog", return_value=source), \
             patch.object(sql.datasets_svc, "get_dataset_by_id", return_value=dataset), \
             patch.object(sql, "_execute_engine_chart_statement",
                          return_value=(result, (["region", "actions"], [[actor, 1]]))) as execute, \
             patch.object(sql.history_svc, "create_history"):
            answer = sql.execute_engine_sql(body, Response(), context)
        return answer, execute

    def test_engine_cached_results_are_scoped_to_principal(self):
        first, first_execute = self._execute("alice@example.com")
        second, second_execute = self._execute("bob@example.com")
        self.assertFalse(first.get("from_cache", False))
        self.assertFalse(second.get("from_cache", False))
        first_execute.assert_called_once()
        second_execute.assert_called_once()
        self.assertEqual(first["rows"], [["alice@example.com", 1]])
        self.assertEqual(second["rows"], [["bob@example.com", 1]])

    def test_engine_cache_key_includes_schema_source_and_result_bound(self):
        first, _ = self._execute("alice@example.com", row_limit=100, schema="public")
        changed_schema, schema_execute = self._execute(
            "alice@example.com", row_limit=100, schema="private")
        changed_source, source_execute = self._execute(
            "alice@example.com", row_limit=100, schema="public", source_id="catalog-2")
        changed_bound, bound_execute = self._execute("alice@example.com", row_limit=25)
        self.assertFalse(first.get("from_cache", False))
        self.assertFalse(changed_schema.get("from_cache", False))
        self.assertFalse(changed_source.get("from_cache", False))
        self.assertFalse(changed_bound.get("from_cache", False))
        schema_execute.assert_called_once()
        source_execute.assert_called_once()
        bound_execute.assert_called_once()


if __name__ == "__main__":
    unittest.main()
