"""Run a disposable, receipt-producing Kaveon product transaction workflow.

This is a bounded product-record workflow check, not general SQL transaction
parity. Writes use random dataset IDs and require an explicit opt-in. A passed
receipt still needs a separate live Fabric receipt and paired comparison.
"""

from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import secrets
import subprocess
import threading
import time
from urllib.parse import quote

import requests


TOKEN_ENV = "KAVEON_QUALIFICATION_TOKEN"


def safe_error(error: BaseException) -> dict:
    """Keep receipts useful without copying request bodies, URLs, or secrets."""
    response = getattr(error, "response", None)
    status = getattr(response, "status_code", None)
    return {"class": type(error).__name__, "http_status": status}


def source_provenance() -> dict:
    runner = Path(__file__)
    repository = runner.resolve().parents[2]
    try:
        commit = subprocess.run(
            ["git", "rev-parse", "HEAD"], cwd=repository, check=True,
            capture_output=True, text=True, timeout=5,
        ).stdout.strip()
        status = subprocess.run(
            ["git", "status", "--porcelain", "--", "engine/qualification"],
            cwd=repository, check=True, capture_output=True, text=True, timeout=5,
        ).stdout.splitlines()
    except (OSError, subprocess.SubprocessError):
        commit, status = None, None
    return {
        "git_commit": commit,
        "qualification_tree_dirty": bool(status) if status is not None else None,
        "qualification_status": status,
        "runner_sha256": hashlib.sha256(runner.read_bytes()).hexdigest(),
    }


def container_details(name: str) -> dict:
    value = json.loads(subprocess.check_output(["docker", "inspect", name], text=True))[0]
    host = value["HostConfig"]
    return {
        "name": name,
        "id": value["Id"],
        "immutable_image_id": value["Image"],
        "running": value["State"]["Running"],
        "limits": {key: host.get(key) for key in (
            "NanoCpus", "Memory", "MemorySwap", "CpusetCpus", "CpuQuota", "CpuPeriod",
        )},
    }


class KaveonClient:
    def __init__(self, endpoint: str, token: str, verify=True, session=None):
        self.endpoint = endpoint.rstrip("/")
        self.token = token
        self.verify = verify
        self._provided_session = session
        self._thread_sessions = threading.local()
        self.active_transactions: set[str] = set()
        if session is not None:
            session.headers.update({"Authorization": "Bearer " + token})
            session.verify = verify

    @property
    def session(self):
        if self._provided_session is not None:
            return self._provided_session
        session = getattr(self._thread_sessions, "session", None)
        if session is None:
            session = requests.Session()
            session.headers.update({"Authorization": "Bearer " + self.token})
            session.verify = self.verify
            self._thread_sessions.session = session
        return session

    def _sql_response(self, statement: str, transaction_id: str | None = None):
        body = {"sql": statement}
        if transaction_id is not None:
            body["transaction_id"] = transaction_id
        response = self.session.post(
            self.endpoint + "/v1/transaction/sql", json=body, timeout=120,
        )
        response.raise_for_status()
        return response

    def sql(self, statement: str, transaction_id: str | None = None):
        response = self._sql_response(statement, transaction_id)
        if not response.content:
            return None
        return response.json()

    def begin(self) -> str:
        value = self.sql("BEGIN")
        transaction_id = value.get("transaction_id") if isinstance(value, dict) else None
        if not isinstance(transaction_id, str) or not transaction_id:
            raise RuntimeError("Kaveon BEGIN did not return a transaction ID")
        self.active_transactions.add(transaction_id)
        return transaction_id

    def commit(self, transaction_id: str) -> str:
        try:
            response = self._sql_response("COMMIT", transaction_id)
        except requests.HTTPError as error:
            self.active_transactions.discard(transaction_id)
            if getattr(error.response, "status_code", None) == 409:
                return "conflict"
            raise
        self.active_transactions.discard(transaction_id)
        body = response.json() if response.content else {}
        if isinstance(body, dict) and body.get("status") == "conflict":
            return "conflict"
        return "committed"

    def rollback(self, transaction_id: str) -> None:
        try:
            self._sql_response("ROLLBACK", transaction_id)
        finally:
            self.active_transactions.discard(transaction_id)

    def point(self, record_id: str):
        response = self.session.get(
            f"{self.endpoint}/v1/product/dataset/{quote(record_id, safe='')}",
            timeout=120,
        )
        if response.status_code == 404:
            return None
        response.raise_for_status()
        return response.json()

    def insert(self, transaction_id: str, record_id: str, document: dict) -> None:
        encoded = json.dumps(document, separators=(",", ":"), sort_keys=True)
        literal = encoded.replace("'", "''")
        self.sql(
            "INSERT INTO kaveon.product.datasets (id, document_json) "
            f"VALUES ('{record_id}', '{literal}')",
            transaction_id,
        )

    def update(self, transaction_id: str, record_id: str, revision: int, document: dict) -> None:
        encoded = json.dumps(document, separators=(",", ":"), sort_keys=True).replace("'", "''")
        self.sql(
            "UPDATE kaveon.product.datasets SET document_json = "
            f"'{encoded}' WHERE id = '{record_id}' AND revision = {int(revision)}",
            transaction_id,
        )

    def delete(self, transaction_id: str, record_id: str, revision: int) -> None:
        self.sql(
            "DELETE FROM kaveon.product.datasets "
            f"WHERE id = '{record_id}' AND revision = {int(revision)}",
            transaction_id,
        )

    def cleanup(self) -> bool:
        success = True
        for transaction_id in list(self.active_transactions):
            try:
                self.rollback(transaction_id)
            except BaseException:
                success = False
        return success


def _expected(record_id: str, revision: int, document: dict) -> bool:
    return (
        isinstance(record_id, str)
        and isinstance(revision, int)
        and isinstance(document, dict)
    )


def _record_matches(value, record_id: str, revision: int, document: dict) -> bool:
    return (
        isinstance(value, dict)
        and value.get("id") == record_id
        and value.get("revision") == revision
        and value.get("document") == document
    )


def _elapsed(start: float) -> float:
    return round((time.perf_counter() - start) * 1000, 3)


def run_workflow(client: KaveonClient, run_id: str, *, image: dict | None = None) -> dict:
    prefix = "kq_" + run_id + "_"
    ids = {
        "rollback": [prefix + "rb_a", prefix + "rb_b"],
        "commit": [prefix + "cm_a", prefix + "cm_b"],
        "race": [prefix + "cas"],
    }
    all_ids = [record_id for group in ids.values() for record_id in group]
    receipt = {
        "schema_version": 1,
        "qualification_scope": "Kaveon local product-record transaction workflow",
        "run_id": run_id,
        "started_at_utc": datetime.now(timezone.utc).isoformat(),
        "source_manifest": source_provenance(),
        "image": image,
        "results": {},
        "cleanup": {"passed": False},
        "limitations": [
            "Product-record transaction workflow only; not general SQL table DML or isolation-level parity.",
            "No comparison, performance, throughput, recovery, or cost claim is made by this receipt.",
        ],
    }
    failure = None
    try:
        # Rollback visibility: uncommitted inserts stay invisible to a separate
        # point-read request, then remain absent after rollback.
        started = time.perf_counter()
        tx = client.begin()
        for record_id in ids["rollback"]:
            client.insert(tx, record_id, {"id": record_id, "probe": "rollback"})
        uncommitted_absent = all(client.point(record_id) is None for record_id in ids["rollback"])
        client.rollback(tx)
        rolled_back_absent = all(client.point(record_id) is None for record_id in ids["rollback"])
        receipt["results"]["rollback_visibility"] = {
            "passed": uncommitted_absent and rolled_back_absent,
            "uncommitted_records_invisible": uncommitted_absent,
            "records_absent_after_rollback": rolled_back_absent,
            "elapsed_ms": _elapsed(started),
        }
        if not receipt["results"]["rollback_visibility"]["passed"]:
            raise RuntimeError("Kaveon rollback visibility invariant failed")

        # A two-record transaction is checked before and after the single commit.
        started = time.perf_counter()
        commit_docs = {record_id: {"id": record_id, "probe": "commit"} for record_id in ids["commit"]}
        tx = client.begin()
        for record_id, document in commit_docs.items():
            client.insert(tx, record_id, document)
        absent_before_commit = all(client.point(record_id) is None for record_id in ids["commit"])
        commit_result = client.commit(tx)
        committed = all(
            _record_matches(client.point(record_id), record_id, 1, document)
            for record_id, document in commit_docs.items()
        )
        receipt["results"]["commit_visibility"] = {
            "passed": absent_before_commit and commit_result == "committed" and committed,
            "records_absent_before_commit": absent_before_commit,
            "both_records_visible_after_commit": committed,
            "state_sha256": hashlib.sha256(json.dumps(
                [[record_id, 1, commit_docs[record_id]] for record_id in sorted(commit_docs)],
                separators=(",", ":"), sort_keys=True,
            ).encode("utf-8")).hexdigest() if committed else None,
            "elapsed_ms": _elapsed(started),
        }
        if not receipt["results"]["commit_visibility"]["passed"]:
            raise RuntimeError("Kaveon commit visibility invariant failed")

        # Both writers stage against the same committed revision before the
        # barrier releases their commits. Exactly one CAS may advance it.
        started = time.perf_counter()
        record_id = ids["race"][0]
        tx = client.begin()
        client.insert(tx, record_id, {"id": record_id, "probe": "cas-base"})
        if client.commit(tx) != "committed":
            raise RuntimeError("Kaveon CAS fixture creation conflicted")
        base = client.point(record_id)
        if not _record_matches(base, record_id, 1, {"id": record_id, "probe": "cas-base"}):
            raise RuntimeError("Kaveon CAS fixture was not visible at revision one")
        writers = []
        for index in range(2):
            writer_tx = client.begin()
            document = {"id": record_id, "probe": f"cas-writer-{index}"}
            client.update(writer_tx, record_id, base["revision"], document)
            writers.append((writer_tx, document))
        barrier = threading.Barrier(2)

        def commit_writer(writer_tx):
            barrier.wait(timeout=30)
            return client.commit(writer_tx)

        with ThreadPoolExecutor(max_workers=2) as pool:
            outcomes = list(pool.map(lambda item: commit_writer(item[0]), writers))
        final = client.point(record_id)
        one_winner = (
            outcomes.count("committed") == 1
            and outcomes.count("conflict") == 1
            and isinstance(final, dict)
            and final.get("id") == record_id
            and final.get("revision") == 2
            and final.get("document") in [document for _, document in writers]
        )
        receipt["results"]["competing_revision_cas"] = {
            "passed": one_winner,
            "outcomes": outcomes,
            "base_revision": base["revision"],
            "final_revision": final.get("revision") if isinstance(final, dict) else None,
            "elapsed_ms": _elapsed(started),
        }
        if not one_winner:
            raise RuntimeError("Kaveon competing revision-CAS invariant failed")
    except BaseException as exc:
        failure = safe_error(exc)
        receipt["failure"] = failure
    finally:
        # First abandon any still-open sessions, then delete all surviving
        # random-ID records in one transaction and verify their absence.
        cleanup_passed = client.cleanup()
        try:
            existing = [(record_id, client.point(record_id)) for record_id in all_ids]
            existing = [(record_id, value) for record_id, value in existing if value is not None]
            if existing:
                cleanup_tx = client.begin()
                for record_id, value in existing:
                    if not _expected(record_id, value.get("revision"), value.get("document")):
                        raise RuntimeError("Kaveon cleanup read returned malformed product data")
                    client.delete(cleanup_tx, record_id, value["revision"])
                cleanup_result = client.commit(cleanup_tx)
                cleanup_passed &= cleanup_result == "committed"
            cleanup_passed &= all(client.point(record_id) is None for record_id in all_ids)
        except BaseException as exc:
            cleanup_passed = False
            receipt["cleanup_error"] = safe_error(exc)
            client.cleanup()
        receipt["cleanup"] = {"passed": cleanup_passed, "record_count": len(all_ids)}
        if not cleanup_passed and failure is None:
            failure = {"class": "CleanupIncomplete", "http_status": None}
            receipt["failure"] = failure
        receipt["status"] = "failed" if failure else "passed"
        receipt["ended_at_utc"] = datetime.now(timezone.utc).isoformat()
    return receipt


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--endpoint", required=True, help="Authenticated Kaveon API base URL")
    parser.add_argument("--container", required=True, help="Docker container serving this Engine/API")
    parser.add_argument("--token-env", default=TOKEN_ENV, help="Environment variable holding a disposable admin token")
    parser.add_argument("--ca-cert", help="Optional CA bundle for the API endpoint")
    parser.add_argument("--output", required=True, type=Path, help="Local sanitized JSON receipt path")
    parser.add_argument("--allow-product-writes", action="store_true", help="Required; confirms this is a disposable qualification target")
    args = parser.parse_args()
    if not args.allow_product_writes:
        parser.error("--allow-product-writes is required for the random-ID transaction probe")
    token = os.getenv(args.token_env)
    if not token:
        parser.error(f"set {args.token_env} to a disposable Kaveon admin token")
    try:
        image = container_details(args.container)
        if not image.get("running"):
            raise RuntimeError("the identified Kaveon container is not running")
        receipt = run_workflow(KaveonClient(args.endpoint, token, args.ca_cert or True), secrets.token_hex(6), image=image)
    except BaseException as exc:
        receipt = {
            "schema_version": 1,
            "qualification_scope": "Kaveon local product-record transaction workflow",
            "status": "failed",
            "failure": safe_error(exc),
            "source_manifest": source_provenance(),
            "cleanup": {"passed": False},
            "limitations": ["No transaction invariants passed because setup or execution failed."],
        }
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(json.dumps(receipt, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    print(f"{receipt['status'].upper()} Kaveon product transaction workflow; receipt: {args.output}")
    return 0 if receipt["status"] == "passed" else 1


if __name__ == "__main__":
    raise SystemExit(main())
