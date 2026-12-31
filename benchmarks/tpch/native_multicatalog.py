"""Exact local differential for a distributed join across two native catalogs.

The fixture copies two TPC-H Tiny Parquet tables into separate local roots.
Trino 483 and Kaveon read those exact files; Kaveon executes with the requested
number of workers. This qualifies native catalog federation only. It does not
qualify registered SQL passthrough connectors or cloud object stores.
"""
from __future__ import annotations

import argparse
import sys
import hashlib
import json
from pathlib import Path
import re
import shutil
import subprocess
import time
import uuid

import requests
from trino.dbapi import connect

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

from benchmarks.tpch import run_local as tpch


ROOT = Path(__file__).resolve().parents[2]
FIXTURE = ROOT / "tmp" / "tpch-float-serial-20261130"
TABLES = ("orders", "customer")
QUERIES = {
    "grouped_join": (
        "SELECT c.c_mktsegment, COUNT(*) AS order_count, "
        "SUM(o.o_custkey) AS customer_key_sum "
        "FROM sourcea.sales.orders o "
        "JOIN sourceb.crm.customer c ON o.o_custkey = c.c_custkey "
        "GROUP BY c.c_mktsegment ORDER BY c.c_mktsegment"
    ),
    "filtered_projection": (
        "SELECT o.o_orderkey, c.c_mktsegment, o.o_orderdate "
        "FROM sourcea.sales.orders o "
        "JOIN sourceb.crm.customer c ON o.o_custkey = c.c_custkey "
        "WHERE c.c_mktsegment = 'BUILDING' "
        "AND o.o_orderdate >= DATE '1995-01-01' "
        "ORDER BY o.o_orderkey LIMIT 25"
    ),
    "left_join_aggregate": (
        "SELECT c.c_mktsegment, COUNT(o.o_orderkey) AS order_count "
        "FROM sourceb.crm.customer c "
        "LEFT JOIN sourcea.sales.orders o ON o.o_custkey = c.c_custkey "
        "GROUP BY c.c_mktsegment ORDER BY c.c_mktsegment"
    ),
    "distinct_dimension": (
        "SELECT DISTINCT c.c_mktsegment "
        "FROM sourcea.sales.orders o "
        "JOIN sourceb.crm.customer c ON o.o_custkey = c.c_custkey "
        "ORDER BY c.c_mktsegment"
    ),
    "empty_result": (
        "SELECT o.o_orderkey, c.c_mktsegment "
        "FROM sourcea.sales.orders o "
        "JOIN sourceb.crm.customer c ON o.o_custkey = c.c_custkey "
        "WHERE o.o_orderkey < 0 ORDER BY o.o_orderkey"
    ),
}
SQL = QUERIES["grouped_join"]


def table_ddl(engine_catalog: str, schema: str, table: str, columns: list[dict],
              location: str, storage_format: str = "parquet") -> str:
    if storage_format not in {"parquet", "delta"}:
        raise ValueError(f"Unsupported native catalog format: {storage_format}")
    defs = ", ".join(f'"{col["name"]}" {col["type"]}' for col in columns)
    return (
        f"CREATE TABLE {engine_catalog}.{schema}.{table} ({defs}) "
        f"WITH (location = '{location}', format = '{storage_format}')"
    )


def trino_table_ddl(catalog: str, schema: str, table: str, columns: list[dict], location: str) -> str:
    defs = ", ".join(f'"{col["name"]}" {col["type"]}' for col in columns)
    return (
        f"CREATE TABLE {catalog}.{schema}.{table} ({defs}) "
        f"WITH (format = 'PARQUET', external_location = 'local://{location}')"
    )


def write_delta_log(table_root: Path, columns: list[dict]) -> str:
    """Wrap existing Parquet files in a minimal, valid Delta v1 snapshot.

    The files stay byte-identical so Trino Hive and Kaveon Delta read the same
    fixture. This helper intentionally supports only the types used by the
    frozen TPC-H customer/orders fixture and rejects anything else.
    """
    delta_type = re.compile(r"^(bigint|double|varchar(?:\(\d+\))?)$", re.IGNORECASE)
    fields = []
    for column in columns:
        declared = str(column["type"]).casefold()
        if declared == "bigint":
            physical = "long"
        elif declared == "double":
            physical = "double"
        elif declared == "varchar" or re.fullmatch(r"varchar\(\d+\)", declared):
            physical = "string"
        else:
            raise ValueError(f"Delta fixture schema type is not qualified: {column['type']}")
        if not delta_type.fullmatch(declared):
            raise ValueError(f"Delta fixture schema type is not qualified: {column['type']}")
        fields.append({
            "name": column["name"],
            "type": physical,
            "nullable": True,
            "metadata": {},
        })
    files = [path for path in sorted(table_root.iterdir()) if path.is_file()]
    if not files:
        raise ValueError("A Delta fixture table must contain at least one Parquet data file")
    log = table_root / "_delta_log"
    log.mkdir()
    actions = [
        {"protocol": {"minReaderVersion": 1, "minWriterVersion": 2}},
        {"metaData": {
            "id": uuid.uuid4().hex,
            "format": {"provider": "parquet", "options": {}},
            "schemaString": json.dumps({"type": "struct", "fields": fields}, separators=(",", ":")),
            "partitionColumns": [],
            "configuration": {},
        }},
        *({"add": {
            "path": path.name,
            "partitionValues": {},
            "size": path.stat().st_size,
            "modificationTime": 0,
            "dataChange": True,
        }} for path in files),
    ]
    commit = log / "00000000000000000000.json"
    commit.write_text(
        "\n".join(json.dumps(action, separators=(",", ":")) for action in actions) + "\n",
        encoding="utf-8",
    )
    return hashlib.sha256(commit.read_bytes()).hexdigest()


def execute(origin: str, sql: str) -> tuple[list[dict], list[list[object]], str | None]:
    from urllib.parse import urlsplit

    parsed = urlsplit(origin)
    with connect(host=parsed.hostname, port=parsed.port, http_scheme=parsed.scheme,
                 user="native-multicatalog-qualification", request_timeout=120) as conn:
        with conn.cursor() as cursor:
            cursor.execute(sql)
            rows = cursor.fetchall()
            columns = [
                {"name": str(col[0]), "type": str(col[1]).lower()}
                for col in (cursor.description or [])
            ]
            return columns, [list(row) for row in rows], tpch.parity.extract_query_id(cursor)


def wait_workers(origin: str, expected: int, timeout: float = 90.0) -> dict:
    deadline = time.monotonic() + timeout
    last = None
    while time.monotonic() < deadline:
        try:
            response = requests.get(origin.rstrip("/") + "/v1/cluster", timeout=3)
            response.raise_for_status()
            last = response.json()
            if last.get("active_workers") == expected and last.get("compatible_workers") == expected:
                return last
        except (requests.RequestException, ValueError):
            pass
        time.sleep(0.25)
    raise TimeoutError(f"Kaveon did not qualify {expected} workers: {last}")


def compare_query(engine_url: str, trino_url: str, name: str, sql: str,
                  worker_names: list[str]) -> dict:
    """Compare one cross-catalog query and prove both workers did task work."""
    trino_columns, trino_rows, trino_query_id = execute(trino_url, sql)
    engine_columns, engine_rows, engine_query_id = execute(engine_url, sql)
    query_record = None
    if engine_query_id:
        response = requests.get(engine_url + "/v1/query/" + engine_query_id, timeout=10)
        if response.ok:
            query_record = response.json()
    stages = (query_record or {}).get("stages") or []
    task_nodes = sorted({
        str(task["node_id"])
        for stage in stages for task in (stage.get("tasks") or [])
        if task.get("node_id")
    })
    workers_with_tasks = sorted(set(worker_names).intersection(task_nodes))
    mode = (query_record or {}).get("execution", {}).get("mode")
    return {
        "name": name,
        "sql": sql,
        "columns_match": engine_columns == trino_columns,
        "rows_match": engine_rows == trino_rows,
        "row_count": len(engine_rows),
        "trino_query_id": trino_query_id,
        "kaveon_query_id": engine_query_id,
        "kaveon_execution_mode": mode,
        "kaveon_stage_count": len(stages),
        "workers_with_query_tasks": workers_with_tasks,
        "all_workers_executed_query_tasks": len(workers_with_tasks) == len(worker_names),
        "trino_columns": trino_columns,
        "kaveon_columns": engine_columns,
        "trino_rows": trino_rows,
        "kaveon_rows": engine_rows,
        "kaveon_query_record": query_record,
        "passed": (
            engine_columns == trino_columns and engine_rows == trino_rows
            and mode == "distributed"
            and len(workers_with_tasks) == len(worker_names)
        ),
    }


def run(args: argparse.Namespace) -> dict:
    fixture = args.fixture.resolve(strict=True)
    fixture_lake, manifest = tpch.load_reusable_fixture(fixture)
    by_name = {entry["name"]: entry for entry in manifest["tables"]}
    if set(TABLES) - by_name.keys():
        raise ValueError("Reusable TPC-H fixture is missing orders or customer")
    run_id = uuid.uuid4().hex[:10]
    work = (args.work_dir or ROOT / "tmp" / f"native-multicatalog-{run_id}").resolve()
    if not work.is_relative_to(ROOT / "tmp") or work.exists():
        raise ValueError("Work directory must be a new directory under repository tmp/")
    work.mkdir(parents=True)
    data = work / "data"
    data.mkdir()
    (data / "sourcea").mkdir()
    (data / "sourceb").mkdir()
    source_paths = {"orders": "sourcea/orders", "customer": "sourceb/customer"}
    file_hashes: dict[str, list[str]] = {}
    delta_log_hashes: dict[str, str] = {}
    for table, target in source_paths.items():
        source = fixture_lake / "tpch-parity" / table
        shutil.copytree(source, data / target)
        if table == "orders":
            source_files = [path for path in sorted((data / target).rglob("*")) if path.is_file()]
            if len(source_files) != 1:
                raise ValueError("The reused orders fixture must contain exactly one source object")
            source_file = source_files[0]
            original = source_file.read_bytes()
            for index in range(1, args.order_file_copies):
                (source_file.parent / f"part-{index:05}.parquet").write_bytes(original)
        if table == args.delta_table:
            delta_log_hashes[table] = write_delta_log(
                data / target, by_name[table]["logical_columns"],
            )
        file_hashes[table] = [
            hashlib.sha256(path.read_bytes()).hexdigest()
            for path in sorted((data / target).rglob("*"))
            if path.is_file() and "_delta_log" not in path.parts
        ]
    catalogs = work / "trino-catalogs"
    catalogs.mkdir()
    properties = (
        "connector.name=hive\n"
        "hive.metastore=file\n"
        "hive.metastore.user=trino\n"
        "hive.non-managed-table-writes-enabled=true\n"
        "fs.local.enabled=true\n"
        "local.location=/\n"
    )
    (catalogs / "sourcea.properties").write_text(
        properties + "hive.metastore.catalog.dir=local:///tmp/native-multicatalog-sourcea\n",
        encoding="utf-8",
    )
    (catalogs / "sourceb.properties").write_text(
        properties + "hive.metastore.catalog.dir=local:///tmp/native-multicatalog-sourceb\n",
        encoding="utf-8",
    )

    trino_name = f"kaveon-native-multicatalog-trino-{run_id}"
    engine_name = f"kaveon-native-multicatalog-engine-{run_id}"
    worker_names = [f"kaveon-native-multicatalog-worker-{i}-{run_id}" for i in range(args.workers)]
    network = f"kaveon-native-multicatalog-{run_id}"
    trino_port, engine_port = tpch.available_port(), tpch.available_port()
    token = uuid.uuid4().hex + uuid.uuid4().hex
    created: list[str] = []
    network_created = False
    try:
        for image in (args.engine_image, args.trino_image):
            tpch.docker("image", "inspect", image)
        tpch.docker("network", "create", network)
        network_created = True
        tpch.start_trino(trino_name, args.trino_image, trino_port, catalogs, data)
        created.append(trino_name)
        trino_url = f"http://127.0.0.1:{trino_port}"
        tpch.wait_http(trino_url + "/v1/info")
        tpch.wait_trino_sql(trino_url)

        # Kaveon gets two native catalogs backed by distinct mounted roots.
        tpch.start_kaveon(
            engine_name, args.engine_image, engine_port,
            ROOT / "engine" / "etc" / "coordinator.toml", data,
            network=network, coordinator_name=engine_name, exchange_token=token,
        )
        created.append(engine_name)
        engine_url = f"http://127.0.0.1:{engine_port}"
        tpch.wait_http(engine_url + "/ready")
        for worker in worker_names:
            tpch.start_kaveon(
                worker, args.engine_image, 0,
                ROOT / "engine" / "etc" / "worker.toml", data,
                network=network, coordinator_name=engine_name,
                is_coordinator=False, exchange_token=token,
            )
            created.append(worker)
        cluster = wait_workers(engine_url, args.workers)

        statements: list[str] = []
        for catalog, base in (("sourcea", "/data/sourcea"), ("sourceb", "/data/sourceb")):
            statements.append(
                f"CREATE CATALOG IF NOT EXISTS {catalog} "
                f"WITH (storage = 'local', base_path = '{base}')"
            )
        for catalog, schema, table in (
            ("sourcea", "sales", "orders"),
            ("sourceb", "crm", "customer"),
        ):
            item = by_name[table]
            statements.append(f"CREATE SCHEMA IF NOT EXISTS {catalog}.{schema}")
            storage_format = "delta" if table == args.delta_table else "parquet"
            statements.append(table_ddl(
                catalog, schema, table, item["logical_columns"], table, storage_format,
            ))
        for statement in statements:
            execute(engine_url, statement)

        # Retain the catalog's declared string metadata next to the query
        # result contract. This distinguishes a declaration that was lost at
        # CREATE TABLE/bootstrap time from one that failed to flow through the
        # grouped distributed result schema.
        engine_describe_columns, engine_describe_rows, _ = execute(
            engine_url, "DESCRIBE sourceb.crm.customer"
        )
        engine_show_create_columns, engine_show_create_rows, _ = execute(
            engine_url, "SHOW CREATE TABLE sourceb.crm.customer"
        )
        try:
            engine_output_columns, engine_output_rows, _ = execute(
                engine_url, f"DESCRIBE OUTPUT {SQL}"
            )
            engine_output_metadata = {
                "columns": engine_output_columns,
                "rows": engine_output_rows,
            }
        except Exception as exc:
            engine_output_metadata = {
                "error_class": type(exc).__name__,
                "error": str(exc),
            }

        # Publish equivalent external Hive tables over the exact same bytes.
        trino_setup: list[str] = []
        for catalog, schema, table in (
            ("sourcea", "sales", "orders"),
            ("sourceb", "crm", "customer"),
        ):
            item = by_name[table]
            trino_setup.append(
                f"CREATE SCHEMA sourcea.sales WITH (location = 'local:///qualification-lake/sourcea/sales')"
                if catalog == "sourcea" else
                f"CREATE SCHEMA sourceb.crm WITH (location = 'local:///qualification-lake/sourceb/crm')"
            )
            trino_setup.append(trino_table_ddl(
                catalog, schema, table, item["logical_columns"],
                f"/qualification-lake/{source_paths[table]}",
            ))
        for statement in trino_setup:
            execute(trino_url, statement)

        query_results = [
            compare_query(engine_url, trino_url, name, sql, worker_names)
            for name, sql in QUERIES.items()
        ]
        primary = query_results[0]
        all_workers_executed = all(
            result["all_workers_executed_query_tasks"] for result in query_results
        )
        report = {
            "run_id": run_id,
            "scope": "local distributed query matrix across two native local-storage catalogs; not SQL passthrough federation",
            "engine_image": args.engine_image,
            "engine_image_id": tpch.docker("image", "inspect", args.engine_image, "--format", "{{.Id}}").stdout.strip(),
            "trino_image": args.trino_image,
            "trino_version": "483",
            "fixture_dataset_id": manifest["dataset_id"],
            "fixture_manifest_sha256": hashlib.sha256((fixture / "dataset-manifest.json").read_bytes()).hexdigest(),
            "input_file_sha256": file_hashes,
            "storage_formats": {
                table: ("delta" if table == args.delta_table else "parquet")
                for table in TABLES
            },
            "delta_log_sha256": delta_log_hashes,
            "workers_expected": args.workers,
            "workers_observed": cluster.get("active_workers"),
            "worker_nodes_with_query_tasks": primary["workers_with_query_tasks"],
            "all_workers_executed_query_tasks": all_workers_executed,
            "orders_file_copies": args.order_file_copies,
            "orders_rows_expected": by_name["orders"]["rows"] * args.order_file_copies,
            "sql": SQL,
            "query_matrix": query_results,
            "query_count": len(query_results),
            "all_queries_passed": all(result["passed"] for result in query_results),
            "kaveon_source_describe": {
                "columns": engine_describe_columns,
                "rows": engine_describe_rows,
            },
            "kaveon_source_show_create": {
                "columns": engine_show_create_columns,
                "rows": engine_show_create_rows,
            },
            "kaveon_describe_output": engine_output_metadata,
            "columns_match": primary["columns_match"],
            "rows_match": primary["rows_match"],
            "row_count": primary["row_count"],
            "trino_query_id": primary["trino_query_id"],
            "kaveon_query_id": primary["kaveon_query_id"],
            "kaveon_query_record": primary["kaveon_query_record"],
            "kaveon_execution_mode": primary["kaveon_execution_mode"],
            "kaveon_stage_count": primary["kaveon_stage_count"],
            "trino_columns": primary["trino_columns"],
            "kaveon_columns": primary["kaveon_columns"],
            "trino_rows": primary["trino_rows"],
            "kaveon_rows": primary["kaveon_rows"],
            "passed": (
                all(result["passed"] for result in query_results)
                and all_workers_executed
            ),
            "source_head": subprocess.run(["git", "rev-parse", "HEAD"], cwd=ROOT,
                                           capture_output=True, text=True, check=True).stdout.strip(),
            "dirty_source_tree": bool(subprocess.run(["git", "status", "--porcelain"], cwd=ROOT,
                                                      capture_output=True, text=True, check=True).stdout.strip()),
        }
        output = (args.output or work / "report.json").resolve()
        if not output.is_relative_to(ROOT / "tmp"):
            raise ValueError("Output must remain under repository tmp/")
        output.parent.mkdir(parents=True, exist_ok=True)
        # Keep exact typed comparisons above; stringify date/decimal-like
        # driver values only at the JSON receipt boundary.
        output.write_text(
            json.dumps(report, indent=2, ensure_ascii=False, default=str) + "\n",
            encoding="utf-8",
        )
        print(json.dumps({key: report[key] for key in (
            "passed", "row_count", "columns_match", "rows_match", "workers_observed",
            "all_workers_executed_query_tasks", "kaveon_execution_mode", "kaveon_stage_count",
            "query_count", "all_queries_passed",
        ) if key != "output"}, indent=2))
        print(f"Report: {output}")
        return report
    finally:
        for name in reversed(created):
            tpch.docker("rm", "--force", name, check=False)
        if network_created:
            tpch.docker("network", "rm", network, check=False)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--engine-image", required=True)
    parser.add_argument("--trino-image", default="trinodb/trino:483")
    parser.add_argument("--fixture", type=Path, default=FIXTURE)
    parser.add_argument("--workers", type=int, choices=(1, 2), default=2)
    parser.add_argument("--delta-table", choices=TABLES,
                        help="Register this native catalog table as Delta; Trino reads the same active Parquet files through Hive")
    parser.add_argument("--order-file-copies", type=int, choices=range(1, 257), default=64,
                        help="Duplicate the immutable orders file to force a distributed-sized fact scan")
    parser.add_argument("--work-dir", type=Path)
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    try:
        report = run(args)
    except Exception as exc:
        parser.error(f"qualification failed: {type(exc).__name__}: {exc}")
    return 0 if report["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
