"""Fail-closed, run-scoped Fabric Warehouse transaction workflow probe.

This probes Fabric Warehouse behavior only. It does not establish SQL
transaction parity with Kaveon product records or general lake-table DML.
Writes are limited to a randomly named schema created by this invocation.
"""

from __future__ import annotations

import argparse
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import re
import statistics
import subprocess
import threading
import time
import uuid


IDENTIFIER = re.compile(r"^[A-Za-z][A-Za-z0-9_]{0,127}$")
CONNECTION_ENV = "KAVEON_FABRIC_ODBC_CONNECTION"


def quote_identifier(value: str) -> str:
    if not IDENTIFIER.fullmatch(value):
        raise ValueError("Unsafe SQL identifier")
    return f"[{value}]"


def safe_error(exc: BaseException) -> dict:
    """Return an error fingerprint without leaking DSNs or SQL parameters."""
    args = getattr(exc, "args", ())
    sqlstate = args[0] if args and isinstance(args[0], str) and re.fullmatch(r"[0-9A-Z]{5}", args[0]) else None
    return {"class": type(exc).__name__, "sqlstate": sqlstate}


def state_digest(rows) -> str:
    payload = json.dumps(rows, ensure_ascii=False, separators=(",", ":"), sort_keys=True).encode("utf-8")
    return hashlib.sha256(payload).hexdigest()


def finalize_status(receipt: dict, failure: dict | None) -> dict | None:
    """A receipt cannot pass if its run-scoped objects were left behind."""
    if failure is None and not receipt.get("cleanup", {}).get("complete", False):
        failure = {"class": "CleanupIncomplete", "sqlstate": None}
        receipt["failure"] = failure
    receipt["status"] = "failed" if failure else "passed"
    return failure


def odbc_attributes(connection_string: str) -> dict[str, str]:
    """Extract only non-secret endpoint attributes from an ODBC string."""
    attributes = {}
    for entry in re.split(r";(?=(?:[^{}]|\{[^{}]*\})*$)", connection_string):
        if "=" not in entry:
            continue
        key, value = entry.split("=", 1)
        key = key.strip().casefold()
        value = value.strip()
        if len(value) >= 2 and value[0] == "{" and value[-1] == "}":
            value = value[1:-1].replace("}}", "}")
        if key in {"server", "address", "addr", "database", "initial catalog"}:
            attributes[key] = value
    return attributes


def normalize_server(value: str) -> str:
    server = value.strip().casefold()
    if server.startswith("tcp:"):
        server = server[4:]
    return server.split(",", 1)[0].rstrip(".")


def verify_endpoint(connection_server: str, expected_server: str) -> None:
    expected = normalize_server(expected_server)
    configured = normalize_server(connection_server)
    if not expected.endswith(".datawarehouse.fabric.microsoft.com"):
        raise RuntimeError("--expected-server must identify a Fabric Warehouse endpoint")
    if configured != expected:
        raise RuntimeError("ODBC endpoint does not match --expected-server")


def verify_target(connection_server: str, actual_database: str, expected_server: str, expected_database: str) -> None:
    verify_endpoint(connection_server, expected_server)
    if actual_database.strip().casefold() != expected_database.strip().casefold():
        raise RuntimeError("Connected database does not match --expected-database")


def _connect(connection_string: str):
    try:
        import pyodbc
    except ImportError as exc:
        raise RuntimeError("pyodbc is required for a live Fabric workflow") from exc
    return pyodbc.connect(connection_string, timeout=15, autocommit=True)


def source_provenance() -> dict:
    repository = Path(__file__).resolve().parents[2]
    script_hash = hashlib.sha256(Path(__file__).read_bytes()).hexdigest()
    try:
        commit = subprocess.run(["git", "rev-parse", "HEAD"], cwd=repository, check=True,
                                capture_output=True, text=True, timeout=5).stdout.strip()
        status = subprocess.run(["git", "status", "--porcelain", "--", "engine/qualification"],
                                cwd=repository, check=True, capture_output=True, text=True,
                                timeout=5).stdout.splitlines()
    except (OSError, subprocess.SubprocessError):
        commit, status = None, None
    return {
        "git_commit": commit,
        "qualification_tree_dirty": bool(status) if status is not None else None,
        "qualification_status": status,
        "runner_sha256": script_hash,
    }


def driver_provenance(connection) -> dict:
    try:
        import pyodbc
        names = {
            "driver_name": "SQL_DRIVER_NAME",
            "driver_version": "SQL_DRIVER_VER",
            "dbms_name": "SQL_DBMS_NAME",
            "dbms_version": "SQL_DBMS_VER",
        }
        return {key: connection.getinfo(getattr(pyodbc, constant))
                for key, constant in names.items() if hasattr(pyodbc, constant)}
    except Exception as exc:
        return {"read_error": safe_error(exc)}


def _fetch_rows(connection, sql: str, params=()):
    cursor = connection.cursor()
    try:
        cursor.execute(sql, *params)
        return [list(row) for row in cursor.fetchall()]
    finally:
        cursor.close()


def _execute(connection, sql: str, params=()):
    cursor = connection.cursor()
    try:
        cursor.execute(sql, *params)
        return cursor.rowcount
    finally:
        cursor.close()


def _target_rows(connection, table: str):
    return _fetch_rows(connection, f"SELECT [id], [revision], [payload] FROM {table} ORDER BY [id]")


def _run_conflict(connection_factory, target: str, record_id: str) -> dict:
    """Qualify competing revision-CAS writes, not unconditional last-write-wins.

    Both sessions read the same revision before either attempts its update. A
    successful writer must then update exactly that observed revision. The
    final row must advance once, and the losing session must either affect no
    rows or receive the database's serialization/deadlock SQLSTATE.
    """
    barrier = threading.Barrier(2, timeout=20)
    outcomes = []
    outcome_lock = threading.Lock()

    def writer(index: int):
        connection = connection_factory()
        started = time.perf_counter()
        outcome = {"writer": index, "committed": False, "error": None, "elapsed_ms": None}
        try:
            _execute(connection, "BEGIN TRANSACTION")
            observed = _fetch_rows(connection, f"SELECT [revision], [payload] FROM {target} WHERE [id] = ?", (record_id,))
            if len(observed) != 1:
                raise RuntimeError("Conflict probe did not read exactly one initial row")
            outcome["observed_revision"] = observed[0][0]
            barrier.wait()
            affected = _execute(
                connection,
                f"UPDATE {target} SET [revision] = [revision] + 1, [payload] = ? "
                "WHERE [id] = ? AND [revision] = ?",
                (f"writer-{index}", record_id, observed[0][0]),
            )
            outcome["cas_update_rows"] = affected
            if affected == 1:
                _execute(connection, "COMMIT TRANSACTION")
                outcome["committed"] = True
            elif affected == 0:
                _execute(connection, "ROLLBACK TRANSACTION")
                outcome["cas_conflict"] = True
            else:
                raise RuntimeError("CAS update did not report an affected-row count")
        except BaseException as exc:
            outcome["error"] = safe_error(exc)
            try:
                _execute(connection, "ROLLBACK TRANSACTION")
            except BaseException:
                pass
        finally:
            outcome["elapsed_ms"] = round((time.perf_counter() - started) * 1000, 3)
            try:
                connection.close()
            finally:
                with outcome_lock:
                    outcomes.append(outcome)

    threads = [threading.Thread(target=writer, args=(index,), daemon=True) for index in range(2)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join(timeout=45)
    if any(thread.is_alive() for thread in threads):
        raise TimeoutError("Concurrent writer probe exceeded 45 seconds")
    outcomes.sort(key=lambda value: value["writer"])
    final_connection = connection_factory()
    try:
        final_rows = _target_rows(final_connection, target)
    finally:
        final_connection.close()
    final = next((row for row in final_rows if row[0] == record_id), None)
    committed = sum(1 for outcome in outcomes if outcome["committed"])
    losers = [outcome for outcome in outcomes if not outcome["committed"]]
    initial_revisions = {outcome.get("observed_revision") for outcome in outcomes}
    loser_rejected = len(losers) == 1 and (
        losers[0].get("cas_conflict") is True
        or (losers[0].get("error") or {}).get("sqlstate") == "40001"
    )
    return {
        "writers": outcomes,
        "committed_writers": committed,
        "final_row": final,
        "initial_revision": next(iter(initial_revisions)) if len(initial_revisions) == 1 else None,
        "one_winner": (
            committed == 1
            and loser_rejected
            and len(initial_revisions) == 1
            and final is not None
            and final[1] == next(iter(initial_revisions)) + 1
            and final[2] in {"writer-0", "writer-1"}
        ),
    }


def _cleanup(connection_factory, schema: str, created_objects: list[str], schema_created: bool) -> dict:
    if not schema_created:
        return {"complete": True, "actions": []}
    actions = []
    connection = connection_factory()
    try:
        for object_name in reversed(created_objects):
            qualified = f"{quote_identifier(schema)}.{quote_identifier(object_name)}"
            try:
                _execute(connection, f"DROP TABLE {qualified}")
                actions.append({"object": object_name, "dropped": True})
            except BaseException as exc:
                actions.append({"object": object_name, "dropped": False, "error": safe_error(exc)})
        try:
            _execute(connection, f"DROP SCHEMA {quote_identifier(schema)}")
            actions.append({"schema_dropped": True})
        except BaseException as exc:
            actions.append({"schema_dropped": False, "error": safe_error(exc)})
    finally:
        connection.close()
    return {"complete": all(item.get("dropped", item.get("schema_dropped", False)) for item in actions), "actions": actions}


def run(args, *, environ=None, connect_factory=None):
    environ = os.environ if environ is None else environ
    if not args.allow_disposable_warehouse_writes:
        raise RuntimeError("Live writes require --allow-disposable-warehouse-writes")
    connection_string = environ.get(args.connection_env, "").strip()
    if not connection_string:
        raise RuntimeError(f"Set {args.connection_env} through approved local secret handling")
    if not args.expected_server or not args.expected_database or not args.region or not args.capacity:
        raise RuntimeError("Expected server, database, region, and capacity declarations are required")
    attrs = odbc_attributes(connection_string)
    configured_server = attrs.get("server") or attrs.get("address") or attrs.get("addr")
    configured_database = attrs.get("database") or attrs.get("initial catalog")
    if not configured_server:
        raise RuntimeError("ODBC connection string must identify its server explicitly")
    verify_endpoint(configured_server, args.expected_server)
    if configured_database and configured_database.strip().casefold() != args.expected_database.strip().casefold():
        raise RuntimeError("ODBC connection database does not match --expected-database")
    connect_factory = connect_factory or (lambda: _connect(connection_string))

    run_id = uuid.uuid4().hex[:12]
    schema_name = f"kaveon_q_{run_id}"
    schema_sql = quote_identifier(schema_name)
    target = f"{schema_sql}.[target]"
    stage = f"{schema_sql}.[stage]"
    failure = None
    created_objects = []
    schema_created = False
    connections = []
    receipt = {
        "schema_version": 1,
        "scope": "fabric_warehouse_transaction_workflow",
        "run_id": run_id,
        "started_at_utc": datetime.now(timezone.utc).isoformat(),
        "source": source_provenance(),
        "expected_server": args.expected_server,
        "expected_database": args.expected_database,
        "provider_capacity_declared": {"region": args.region, "sku": args.capacity},
        "pyodbc_version": None,
        "product_endpoint": "Microsoft Fabric Warehouse",
        "connection_string_recorded": False,
        "results": {},
        "cleanup": {"complete": False, "actions": []},
        "limitations": [
            "Fabric Warehouse workflow only; not general SQL transaction parity with Kaveon.",
            "No performance or cost claim; this run prioritizes transactional invariants.",
        ],
    }
    try:
        primary = connect_factory()
        connections.append(primary)
        try:
            import pyodbc
            receipt["pyodbc_version"] = getattr(pyodbc, "version", None)
        except ImportError:
            pass
        identity = _fetch_rows(primary, "SELECT CONVERT(nvarchar(128), SERVERPROPERTY('ServerName')), DB_NAME()")
        if len(identity) != 1 or len(identity[0]) != 2 or not all(identity[0]):
            raise RuntimeError("Could not identify the connected Fabric server and database")
        server_property, actual_database = map(str, identity[0])
        verify_target(configured_server, actual_database, args.expected_server, args.expected_database)
        receipt["configured_server"] = normalize_server(configured_server)
        receipt["server_property"] = server_property
        receipt["actual_database"] = actual_database
        receipt["driver"] = driver_provenance(primary)
        receipt["session_id"] = _fetch_rows(primary, "SELECT @@SPID")[0][0]
        receipt["dbms_version"] = _fetch_rows(primary, "SELECT @@VERSION")[0][0]

        # A random run-scoped schema prevents collision with application data.
        _execute(primary, f"CREATE SCHEMA {schema_sql}")
        schema_created = True
        _execute(primary, f"CREATE TABLE {target} ([id] nvarchar(120) NOT NULL, [revision] int NOT NULL, [payload] nvarchar(160) NOT NULL)")
        created_objects.append("target")
        _execute(primary, f"CREATE TABLE {stage} ([id] nvarchar(120) NOT NULL, [revision] int NOT NULL, [payload] nvarchar(160) NOT NULL)")
        created_objects.append("stage")
        _execute(primary, f"INSERT INTO {target} ([id], [revision], [payload]) VALUES (?, 1, ?)", ("race", "baseline"))
        baseline = _target_rows(primary, target)
        baseline_hash = state_digest(baseline)
        receipt["baseline_state_sha256"] = baseline_hash

        observer = connect_factory()
        connections.append(observer)
        before = time.perf_counter()
        _execute(primary, "BEGIN TRANSACTION")
        _execute(primary, f"INSERT INTO {stage} ([id], [revision], [payload]) VALUES (?, ?, ?), (?, ?, ?)",
                 ("race", 2, "rolled-back-update", "rollback-only", 1, "rollback-only"))
        _execute(primary, f"MERGE {target} AS t USING {stage} AS s ON t.[id] = s.[id] "
                          "WHEN MATCHED THEN UPDATE SET [revision] = s.[revision], [payload] = s.[payload] "
                          "WHEN NOT MATCHED THEN INSERT ([id], [revision], [payload]) VALUES (s.[id], s.[revision], s.[payload]);")
        own = _target_rows(primary, target)
        other = _target_rows(observer, target)
        staged_elsewhere = _fetch_rows(observer, f"SELECT [id] FROM {stage} WHERE [id] = ?", ("rollback-only",))
        rollback_visibility = own != baseline and other == baseline and not staged_elsewhere
        _execute(primary, "ROLLBACK TRANSACTION")
        after_rollback = _target_rows(observer, target)
        rollback = {
            "passed": rollback_visibility and after_rollback == baseline,
            "own_transaction_saw_write": own != baseline,
            "other_connection_saw_baseline": other == baseline,
            "other_connection_saw_no_uncommitted_stage": not staged_elsewhere,
            "state_after_rollback_sha256": state_digest(after_rollback),
            "elapsed_ms": round((time.perf_counter() - before) * 1000, 3),
        }
        receipt["results"]["rollback_visibility"] = rollback
        if not rollback["passed"]:
            raise RuntimeError("Fabric rollback visibility invariant failed")

        before = time.perf_counter()
        _execute(primary, "BEGIN TRANSACTION")
        _execute(primary, f"INSERT INTO {stage} ([id], [revision], [payload]) VALUES (?, ?, ?), (?, ?, ?)",
                 ("race", 2, "committed-update", "committed-insert", 1, "committed-insert"))
        _execute(primary, f"MERGE {target} AS t USING {stage} AS s ON t.[id] = s.[id] "
                          "WHEN MATCHED THEN UPDATE SET [revision] = s.[revision], [payload] = s.[payload] "
                          "WHEN NOT MATCHED THEN INSERT ([id], [revision], [payload]) VALUES (s.[id], s.[revision], s.[payload]);")
        _execute(primary, "COMMIT TRANSACTION")
        after_commit = _target_rows(observer, target)
        expected_commit = [["committed-insert", 1, "committed-insert"], ["race", 2, "committed-update"]]
        commit = {
            "passed": after_commit == expected_commit,
            "state_sha256": state_digest(after_commit),
            "expected_state_sha256": state_digest(expected_commit),
            "elapsed_ms": round((time.perf_counter() - before) * 1000, 3),
        }
        receipt["results"]["commit_visibility"] = commit
        if not commit["passed"]:
            raise RuntimeError("Fabric commit state invariant failed")

        before = time.perf_counter()
        conflict = _run_conflict(connect_factory, target, "race")
        conflict["elapsed_ms_p50"] = round(statistics.median(item["elapsed_ms"] for item in conflict["writers"]), 3)
        receipt["results"]["competing_writers"] = conflict
        if not conflict["one_winner"]:
            raise RuntimeError("Fabric competing-writer invariant failed")

        before = time.perf_counter()
        error_observed = None
        _execute(primary, "BEGIN TRANSACTION")
        _execute(primary, f"INSERT INTO {target} ([id], [revision], [payload]) VALUES (?, 1, ?)", ("error-only", "must-rollback"))
        try:
            _fetch_rows(primary, "SELECT CONVERT(int, N'not-an-int')")
        except BaseException as exc:
            error_observed = safe_error(exc)
        # Fabric documents that a statement failure aborts the entire explicit
        # transaction. Record that behavior directly; issue ROLLBACK only if
        # the server still reports an active transaction.
        transaction_state = _fetch_rows(primary, "SELECT XACT_STATE(), @@TRANCOUNT")
        if len(transaction_state) != 1 or len(transaction_state[0]) != 2:
            raise RuntimeError("Could not inspect transaction state after the statement error")
        xact_state, transaction_count = transaction_state[0]
        automatically_aborted = int(transaction_count) == 0
        if not automatically_aborted:
            _execute(primary, "ROLLBACK TRANSACTION")
        final_transaction_state = _fetch_rows(primary, "SELECT XACT_STATE(), @@TRANCOUNT")
        if len(final_transaction_state) != 1 or len(final_transaction_state[0]) != 2:
            raise RuntimeError("Could not verify transaction cleanup after the statement error")
        final_xact_state, final_transaction_count = final_transaction_state[0]
        error_rows = _fetch_rows(observer, f"SELECT [id] FROM {target} WHERE [id] = ?", ("error-only",))
        error_case = {
            "passed": error_observed is not None and automatically_aborted and not error_rows and int(final_transaction_count) == 0,
            "error": error_observed,
            "xact_state_after_error": xact_state,
            "transaction_count_after_error": transaction_count,
            "transaction_aborted_by_engine": automatically_aborted,
            "xact_state_after_cleanup": final_xact_state,
            "transaction_count_after_cleanup": final_transaction_count,
            "partial_write_visible_after_cleanup": bool(error_rows),
            "elapsed_ms": round((time.perf_counter() - before) * 1000, 3),
        }
        receipt["results"]["statement_error_rollback"] = error_case
        if not error_case["passed"]:
            raise RuntimeError("Fabric statement-error rollback invariant failed")
    except BaseException as exc:
        failure = safe_error(exc)
        receipt["failure"] = failure
    finally:
        for connection in connections:
            try:
                connection.close()
            except BaseException:
                pass
        try:
            receipt["cleanup"] = _cleanup(connect_factory, schema_name, created_objects, schema_created)
        except BaseException as exc:
            receipt["cleanup"] = {"complete": False, "error": safe_error(exc), "actions": []}
        receipt["ended_at_utc"] = datetime.now(timezone.utc).isoformat()
        failure = finalize_status(receipt, failure)
        output = Path(args.output)
        output.parent.mkdir(parents=True, exist_ok=True)
        output.write_text(json.dumps(receipt, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    return receipt


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--expected-server", required=True, help="Exact Fabric Warehouse endpoint hostname, ending in .datawarehouse.fabric.microsoft.com")
    parser.add_argument("--expected-database", required=True, help="Exact DB_NAME() value for the disposable Warehouse")
    parser.add_argument("--region", required=True, help="Operator-declared Fabric capacity region")
    parser.add_argument("--capacity", required=True, help="Operator-declared Fabric capacity SKU")
    parser.add_argument("--connection-env", default=CONNECTION_ENV, help="Environment variable holding the ODBC connection string")
    parser.add_argument("--output", required=True, help="Local sanitized JSON receipt path")
    parser.add_argument("--allow-disposable-warehouse-writes", action="store_true", help="Required; confirms this is an approved disposable Warehouse")
    args = parser.parse_args()
    receipt = run(args)
    print(f"{receipt['status'].upper()} Fabric transaction workflow; receipt: {args.output}")
    if receipt["status"] != "passed":
        raise SystemExit(1)


if __name__ == "__main__":
    main()
