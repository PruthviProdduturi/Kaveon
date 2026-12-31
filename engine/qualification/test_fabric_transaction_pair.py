"""Fail-closed tests for the Fabric/Kaveon workflow-invariant comparison."""

from __future__ import annotations

import unittest

from engine.qualification.fabric_transaction_pair import compare


def fabric_receipt() -> dict:
    return {
        "schema_version": 1,
        "scope": "fabric_warehouse_transaction_workflow",
        "product_endpoint": "Microsoft Fabric Warehouse",
        "run_id": "abc123",
        "expected_server": "sample.datawarehouse.fabric.microsoft.com",
        "configured_server": "sample.datawarehouse.fabric.microsoft.com",
        "expected_database": "qualification",
        "actual_database": "qualification",
        "dbms_version": "Fabric Warehouse test version",
        "driver": {"driver_version": "18.0"},
        "source": {"runner_sha256": "c" * 64},
        "status": "passed",
        "results": {
            "rollback_visibility": {"passed": True},
            "commit_visibility": {"passed": True},
            "competing_writers": {"one_winner": True},
        },
        "cleanup": {"complete": True},
    }


def kaveon_receipt() -> dict:
    return {
        "qualification_scope": "Kaveon local product-record durability and restart recovery",
        "status": "passed",
        "rollback_visibility": {"passed": True},
        "commit_visibility": {"passed": True},
        "competing_revision_cas": {"passed": True},
        "cleanup": {"passed": True},
    }


class FabricTransactionPairTests(unittest.TestCase):
    def test_matching_live_fabric_and_kaveon_receipts_qualify_only_shared_invariants(self):
        report = compare(fabric_receipt(), kaveon_receipt(), fabric_sha256="a" * 64, kaveon_sha256="b" * 64)
        self.assertTrue(report["qualified"])
        self.assertEqual(report["claim"], "shared_transaction_workflow_invariants_observed")
        self.assertEqual(
            set(report["checks"]["shared_invariants"]),
            {"rollback_isolation", "atomic_commit_visibility", "one_coherent_competing_writer", "run_objects_cleaned"},
        )
        self.assertTrue(any("does not establish general sql transaction" in item.casefold() for item in report["limitations"]))

    def test_failed_shared_invariant_prevents_qualification(self):
        fabric = fabric_receipt()
        fabric["results"]["rollback_visibility"]["passed"] = False
        report = compare(fabric, kaveon_receipt())
        self.assertFalse(report["qualified"])
        self.assertFalse(report["checks"]["shared_invariants"]["rollback_isolation"]["matched"])

    def test_fabric_mock_or_local_only_receipt_cannot_be_called_live(self):
        fabric = fabric_receipt()
        fabric["scope"] = "fabric_warehouse_transaction_workflow_mock"
        report = compare(fabric, kaveon_receipt())
        self.assertFalse(report["qualified"])
        self.assertFalse(report["checks"]["fabric_receipt_has_live_identity_and_passed"])

    def test_fabric_receipt_without_verified_target_identity_fails_closed(self):
        fabric = fabric_receipt()
        fabric["actual_database"] = "production"
        report = compare(fabric, kaveon_receipt())
        self.assertFalse(report["qualified"])
        self.assertFalse(report["checks"]["fabric_receipt_has_live_identity_and_passed"])

    def test_missing_cleanup_or_failed_receipt_fails_closed(self):
        kaveon = kaveon_receipt()
        kaveon["cleanup"]["passed"] = False
        report = compare(fabric_receipt(), kaveon)
        self.assertFalse(report["qualified"])
        self.assertFalse(report["checks"]["shared_invariants"]["run_objects_cleaned"]["matched"])


if __name__ == "__main__":
    unittest.main()
