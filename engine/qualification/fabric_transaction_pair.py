"""Compare shared transaction-workflow invariants from Fabric and Kaveon receipts.

The two systems expose different transaction surfaces. This gate compares only
the customer-visible workflow guarantees represented in both receipts; it does
not claim SQL transaction parity, matching isolation levels, or performance.
"""

from __future__ import annotations

import argparse
from datetime import datetime, timezone
import hashlib
import json
from pathlib import Path
from typing import Any


LIMITATIONS = [
    "Compares workflow invariants only; Fabric Warehouse tables and Kaveon product records are different storage models.",
    "Does not establish general SQL transaction or isolation-level parity.",
    "Does not compare performance, throughput, capacity consumption, or cost.",
    "Does not replace a live Fabric receipt or a live Kaveon deployment receipt.",
]


def _read_receipt(path: Path, label: str) -> tuple[dict[str, Any], str]:
    raw = path.read_bytes()
    value = json.loads(raw)
    if not isinstance(value, dict):
        raise ValueError(f"{label} receipt must be a JSON object")
    return value, hashlib.sha256(raw).hexdigest()


def _fabric_checks(receipt: dict[str, Any]) -> dict[str, bool]:
    results = receipt.get("results")
    results = results if isinstance(results, dict) else {}
    rollback = results.get("rollback_visibility")
    rollback = rollback if isinstance(rollback, dict) else {}
    commit = results.get("commit_visibility")
    commit = commit if isinstance(commit, dict) else {}
    writers = results.get("competing_writers")
    writers = writers if isinstance(writers, dict) else {}
    cleanup = receipt.get("cleanup")
    cleanup = cleanup if isinstance(cleanup, dict) else {}
    return {
        "receipt_passed": receipt.get("status") == "passed",
        "rollback_isolation": rollback.get("passed") is True,
        "atomic_commit_visibility": commit.get("passed") is True,
        "one_coherent_competing_writer": writers.get("one_winner") is True,
        "run_objects_cleaned": cleanup.get("complete") is True,
    }


def _kaveon_checks(receipt: dict[str, Any]) -> dict[str, bool]:
    rollback = receipt.get("rollback_visibility")
    rollback = rollback if isinstance(rollback, dict) else {}
    commit = receipt.get("commit_visibility")
    commit = commit if isinstance(commit, dict) else {}
    writers = receipt.get("competing_revision_cas")
    writers = writers if isinstance(writers, dict) else {}
    cleanup = receipt.get("cleanup")
    cleanup = cleanup if isinstance(cleanup, dict) else {}
    return {
        "receipt_passed": receipt.get("status") == "passed",
        "rollback_isolation": rollback.get("passed") is True,
        "atomic_commit_visibility": commit.get("passed") is True,
        "one_coherent_competing_writer": writers.get("passed") is True,
        "run_objects_cleaned": cleanup.get("passed") is True,
    }


def _fabric_receipt_is_identified(receipt: dict[str, Any]) -> bool:
    source = receipt.get("source")
    source = source if isinstance(source, dict) else {}
    expected_server = str(receipt.get("expected_server") or "").casefold().rstrip(".")
    configured_server = str(receipt.get("configured_server") or "").casefold().rstrip(".")
    expected_database = str(receipt.get("expected_database") or "").casefold()
    actual_database = str(receipt.get("actual_database") or "").casefold()
    driver = receipt.get("driver")
    driver = driver if isinstance(driver, dict) else {}
    has_driver_version = bool(driver.get("driver_version") or driver.get("dbms_version"))
    return (
        receipt.get("schema_version") == 1
        and bool(receipt.get("run_id"))
        and expected_server.endswith(".datawarehouse.fabric.microsoft.com")
        and configured_server == expected_server
        and bool(expected_database)
        and actual_database == expected_database
        and bool(receipt.get("dbms_version"))
        and has_driver_version
        and isinstance(source.get("runner_sha256"), str)
        and len(source["runner_sha256"]) == 64
    )


def compare(fabric: dict[str, Any], kaveon: dict[str, Any], *,
            fabric_sha256: str | None = None,
            kaveon_sha256: str | None = None) -> dict[str, Any]:
    """Produce a fail-closed comparison without normalizing different semantics."""
    fabric_is_live = (
        fabric.get("scope") == "fabric_warehouse_transaction_workflow"
        and fabric.get("product_endpoint") == "Microsoft Fabric Warehouse"
        and _fabric_receipt_is_identified(fabric)
    )
    kaveon_scope = str(kaveon.get("qualification_scope") or "")
    kaveon_is_transaction_receipt = kaveon_scope.startswith("Kaveon local product-record") or kaveon_scope.startswith("Kaveon live product-record")

    fabric_checks = _fabric_checks(fabric)
    kaveon_checks = _kaveon_checks(kaveon)
    invariant_names = (
        "rollback_isolation",
        "atomic_commit_visibility",
        "one_coherent_competing_writer",
        "run_objects_cleaned",
    )
    comparisons = {
        name: {
            "fabric": fabric_checks[name],
            "kaveon": kaveon_checks[name],
            "matched": fabric_checks[name] and kaveon_checks[name],
        }
        for name in invariant_names
    }
    receipts_valid = (
        fabric_is_live
        and kaveon_is_transaction_receipt
        and fabric_checks["receipt_passed"]
        and kaveon_checks["receipt_passed"]
    )
    all_invariants = all(item["matched"] for item in comparisons.values())
    qualified = receipts_valid and all_invariants
    return {
        "schema_version": 1,
        "generated_at_utc": datetime.now(timezone.utc).isoformat(),
        "claim": "shared_transaction_workflow_invariants_observed" if qualified else "not_qualified",
        "qualified": qualified,
        "scope": "Rollback visibility, atomic commit visibility, one-winner concurrent update, and run-scoped cleanup only.",
        "receipt_identity": {
            "fabric": {
                "scope": fabric.get("scope"),
                "database": fabric.get("actual_database"),
                "server": fabric.get("configured_server"),
                "run_id": fabric.get("run_id"),
                "receipt_sha256": fabric_sha256,
                "source": fabric.get("source"),
            },
            "kaveon": {
                "qualification_scope": kaveon_scope,
                "image_id": (kaveon.get("image") or {}).get("immutable_image_id") if isinstance(kaveon.get("image"), dict) else None,
                "run_id": kaveon.get("run_id") or kaveon.get("container_name"),
                "receipt_sha256": kaveon_sha256,
                "source": kaveon.get("source_manifest"),
            },
        },
        "checks": {
            "fabric_receipt_has_live_identity_and_passed": fabric_is_live and fabric_checks["receipt_passed"],
            "kaveon_receipt_is_product_transaction_run_and_passed": kaveon_is_transaction_receipt and kaveon_checks["receipt_passed"],
            "shared_invariants": comparisons,
        },
        "limitations": LIMITATIONS,
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--fabric", required=True, type=Path, help="Sanitized live Fabric transaction-workflow receipt")
    parser.add_argument("--kaveon", required=True, type=Path, help="Kaveon local or live product-record workflow receipt")
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()
    fabric, fabric_hash = _read_receipt(args.fabric, "Fabric")
    kaveon, kaveon_hash = _read_receipt(args.kaveon, "Kaveon")
    report = compare(fabric, kaveon, fabric_sha256=fabric_hash, kaveon_sha256=kaveon_hash)
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(json.dumps(report, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    print(f"{report['claim']}: {args.output}")
    return 0 if report["qualified"] else 2


if __name__ == "__main__":
    raise SystemExit(main())
