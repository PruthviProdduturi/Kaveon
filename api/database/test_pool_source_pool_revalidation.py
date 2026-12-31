"""Registered source pools must follow the live KaveonDB source definition."""

import queue
import threading
import unittest
from unittest.mock import patch

import database.pool as pool


class PoolStub:
    def __init__(self):
        self.lock = threading.Lock()
        self.all_connections = []
        self.available = queue.Queue()


class RegisteredSourcePoolRevalidationTests(unittest.TestCase):
    def setUp(self):
        self.old_registered = pool._registered_pools.copy()
        self.old_pools = pool._pools.copy()
        pool._registered_pools.clear()
        pool._pools.clear()

    def tearDown(self):
        pool._registered_pools.clear()
        pool._registered_pools.update(self.old_registered)
        pool._pools.clear()
        pool._pools.update(self.old_pools)

    @staticmethod
    def source(endpoint="Server=one;Database=warehouse;", source_id="17"):
        return {
            "id": source_id,
            "type": "fabric_sql",
            "database_name": "warehouse",
            "connection_string": endpoint,
        }

    def _outside_deployment_sources(self):
        return (
            patch.object(pool, "_live_meta_db", return_value="control"),
            patch.object(pool, "_aad_dbs", return_value={"analytics"}),
        )

    def test_reuses_pool_only_after_revalidating_the_registered_source(self):
        created = [PoolStub()]
        with self._outside_deployment_sources()[0], \
             self._outside_deployment_sources()[1], \
             patch.object(pool, "_resolve_data_source", return_value=self.source()) as resolve, \
             patch.object(pool, "ConnectionPool", side_effect=lambda *args, **kwargs: created[0]) as construct:
            first = pool.get_connection_pool("warehouse", "alice@example.com", "Analyst")
            second = pool.get_connection_pool("warehouse", "alice@example.com", "Analyst")

        self.assertIs(first, second)
        self.assertEqual(resolve.call_count, 2)
        construct.assert_called_once()
        self.assertNotIn("warehouse", pool._pools,
                         "external names must not alias internal metadata pools")

    def test_deactivation_invalidates_an_existing_source_pool(self):
        with self._outside_deployment_sources()[0], \
             self._outside_deployment_sources()[1], \
             patch.object(pool, "_resolve_data_source", return_value=self.source()), \
             patch.object(pool, "ConnectionPool", return_value=PoolStub()):
            pool.get_connection_pool("warehouse", "alice@example.com", "Analyst")
            with patch.object(pool, "_resolve_data_source", return_value=None):
                with self.assertRaises(pool.UnknownDataSource):
                    pool.get_connection_pool("warehouse", "alice@example.com", "Analyst")

    def test_endpoint_or_credential_rotation_replaces_the_pool(self):
        first_pool, second_pool = PoolStub(), PoolStub()
        with self._outside_deployment_sources()[0], \
             self._outside_deployment_sources()[1], \
             patch.object(pool, "ConnectionPool", side_effect=[first_pool, second_pool]), \
             patch.object(pool, "_resolve_data_source", side_effect=[
                 self.source(endpoint="Server=one;Database=warehouse;"),
                 self.source(endpoint="Server=two;Database=warehouse;"),
             ]):
            first = pool.get_connection_pool("warehouse", "alice@example.com", "Analyst")
            second = pool.get_connection_pool("warehouse", "alice@example.com", "Analyst")

        self.assertIs(first, first_pool)
        self.assertIs(second, second_pool)
        self.assertIs(pool._registered_pools["17"][1], second_pool)


if __name__ == "__main__":
    unittest.main()
