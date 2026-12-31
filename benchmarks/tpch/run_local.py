"""Provision tiny identical TPC-H Parquet data, then qualify Trino/Kaveon locally.

The fixture is exported by Trino's deterministic ``tpch.tiny`` connector into
Parquet. Trino and Kaveon then read those exact files. All Docker resources are
uniquely named and removed by this process; fixture files and reports are kept
under the selected work directory for inspection.
"""
from __future__ import annotations

import argparse
import sys
import hashlib
import json
from pathlib import Path
import socket
import subprocess
import shutil
import secrets
import time
import uuid

import requests
from trino.dbapi import connect
from trino.exceptions import TrinoQueryError

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

from benchmarks.tpch import compare as parity


ROOT = Path(__file__).resolve().parents[2]
DEFAULT_ENGINE_IMAGE = "kaveon-engine:superiority-20261127"
DEFAULT_TRINO_IMAGE = "trinodb/trino:483"
TABLES = ("region", "nation", "supplier", "part", "partsupp", "customer", "orders", "lineitem")
Q1_DECIMAL_COLUMNS = {
    "l_quantity": "decimal(15, 2)",
    "l_extendedprice": "decimal(15, 2)",
    "l_discount": "decimal(15, 2)",
    "l_tax": "decimal(15, 2)",
}
TPCH_COLUMNS = {
    "region": [("regionkey", "r_regionkey"), ("name", "r_name"), ("comment", "r_comment")],
    "nation": [("nationkey", "n_nationkey"), ("name", "n_name"), ("regionkey", "n_regionkey"), ("comment", "n_comment")],
    "supplier": [("suppkey", "s_suppkey"), ("name", "s_name"), ("address", "s_address"),
                 ("nationkey", "s_nationkey"), ("phone", "s_phone"), ("acctbal", "s_acctbal"),
                 ("comment", "s_comment")],
    "part": [("partkey", "p_partkey"), ("name", "p_name"), ("mfgr", "p_mfgr"),
             ("brand", "p_brand"), ("type", "p_type"), ("size", "p_size"),
             ("container", "p_container"), ("retailprice", "p_retailprice"), ("comment", "p_comment")],
    "partsupp": [("partkey", "ps_partkey"), ("suppkey", "ps_suppkey"),
                 ("availqty", "ps_availqty"), ("supplycost", "ps_supplycost"),
                 ("comment", "ps_comment")],
    "customer": [("custkey", "c_custkey"), ("name", "c_name"), ("address", "c_address"),
                 ("nationkey", "c_nationkey"), ("phone", "c_phone"), ("acctbal", "c_acctbal"),
                 ("mktsegment", "c_mktsegment"), ("comment", "c_comment")],
    "orders": [("orderkey", "o_orderkey"), ("custkey", "o_custkey"),
               ("orderstatus", "o_orderstatus"), ("totalprice", "o_totalprice"),
               ("orderdate", "o_orderdate"), ("orderpriority", "o_orderpriority"),
               ("clerk", "o_clerk"), ("shippriority", "o_shippriority"), ("comment", "o_comment")],
    "lineitem": [("orderkey", "l_orderkey"), ("partkey", "l_partkey"), ("suppkey", "l_suppkey"),
                 ("linenumber", "l_linenumber"), ("quantity", "l_quantity"),
                 ("extendedprice", "l_extendedprice"), ("discount", "l_discount"),
                 ("tax", "l_tax"), ("returnflag", "l_returnflag"), ("linestatus", "l_linestatus"),
                 ("shipdate", "l_shipdate"), ("commitdate", "l_commitdate"),
                 ("receiptdate", "l_receiptdate"), ("shipinstruct", "l_shipinstruct"),
                 ("shipmode", "l_shipmode"), ("comment", "l_comment")],
}


def available_port() -> int:
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        return int(listener.getsockname()[1])


def docker(*args: str, check: bool = True) -> subprocess.CompletedProcess[str]:
    return subprocess.run(["docker", *args], capture_output=True, text=True, check=check)


def wait_http(url: str, *, timeout_seconds: int = 180) -> None:
    deadline = time.monotonic() + timeout_seconds
    last = None
    while time.monotonic() < deadline:
        try:
            response = requests.get(url, timeout=3)
            if response.ok:
                return
            last = f"HTTP {response.status_code}"
        except requests.RequestException as error:
            last = f"{type(error).__name__}: {error}"
        time.sleep(1)
    raise TimeoutError(f"Service did not become ready at {url}: {last}")


def wait_catalog_sync(kaveon_url: str, expected_workers: int, *, timeout_seconds: int = 60) -> int:
    """Keep post-DDL catalog propagation out of the SQL execution interval."""
    started = time.monotonic()
    deadline = started + timeout_seconds
    last = None
    while time.monotonic() < deadline:
        try:
            response = requests.get(kaveon_url.rstrip("/") + "/v1/cluster", timeout=3)
            response.raise_for_status()
            status = response.json()
            active = int(status.get("active_workers", 0))
            compatible = int(status.get("compatible_workers", 0))
            last = {"active_workers": active, "compatible_workers": compatible}
            if active >= expected_workers and compatible >= expected_workers:
                return round((time.monotonic() - started) * 1000)
        except (requests.RequestException, ValueError, TypeError) as error:
            last = f"{type(error).__name__}: {error}"
        time.sleep(0.25)
    raise TimeoutError(
        f"{expected_workers} workers did not adopt the registered catalog snapshot: {last}"
    )


def wait_trino_sql(url: str, *, timeout_seconds: int = 180) -> None:
    """Wait beyond /v1/info readiness until the Trino coordinator accepts SQL."""
    parsed = parity.local_endpoint(url)
    deadline = time.monotonic() + timeout_seconds
    last = None
    while time.monotonic() < deadline:
        try:
            with connect(host=parsed.hostname, port=parsed.port, http_scheme=parsed.scheme,
                         user="local-tpch-readiness", request_timeout=5) as connection:
                with connection.cursor() as cursor:
                    cursor.execute("SELECT 1")
                    cursor.fetchone()
            return
        except Exception as error:
            last = f"{type(error).__name__}: {error}"
            time.sleep(2)
    raise TimeoutError(f"Trino did not accept SQL at {url}: {last}")


def write_trino_catalogs(directory: Path) -> None:
    directory.mkdir(parents=True, exist_ok=True)
    (directory / "tpch.properties").write_text("connector.name=tpch\n", encoding="utf-8")
    (directory / "lake.properties").write_text(
        "connector.name=hive\n"
        "hive.metastore=file\n"
        "hive.metastore.catalog.dir=local:///tmp/tpch-parity-metastore\n"
        "hive.metastore.user=trino\n"
        "hive.non-managed-table-writes-enabled=true\n"
        "fs.local.enabled=true\n"
        "local.location=/\n",
        encoding="utf-8",
    )


def select_queries(
    query_ids: list[str] | None,
    query_file: Path = parity.QUERY_FILE,
) -> list[dict[str, str]]:
    """Return all numbered cases or the requested ordered subset."""
    is_canonical = query_file.resolve() == parity.QUERY_FILE.resolve()
    cases = parity.load_queries(query_file, require_all=is_canonical)
    if not query_ids:
        return cases
    valid = {case["name"] for case in cases}
    invalid = [query_id for query_id in query_ids if query_id not in valid]
    if invalid:
        raise ValueError(f"Unknown TPC-H query ID(s): {', '.join(invalid)}. Use Q1 through Q22.")
    if len(query_ids) != len(set(query_ids)):
        raise ValueError("Each --query ID may be supplied only once.")
    requested = set(query_ids)
    return [case for case in cases if case["name"] in requested]


def write_query_file(
    directory: Path,
    query_ids: list[str] | None,
    source: Path = parity.QUERY_FILE,
) -> Path:
    """Write selected SQL from the canonical or a numbered comparison corpus."""
    selected = select_queries(query_ids, source)
    path = directory / "queries.sql"
    content = "\n\n".join(f"-- {case['name']}\n{case['sql']};" for case in selected) + "\n"
    path.write_text(content, encoding="utf-8")
    return path


def load_reusable_fixture(fixture_work: Path) -> tuple[Path, dict]:
    """Load an immutable prior export after verifying every declared file."""
    fixture_work = fixture_work.resolve()
    if not fixture_work.is_relative_to(ROOT / "tmp"):
        raise ValueError("A reusable fixture must remain beneath repo tmp/.")
    manifest_path = fixture_work / "dataset-manifest.json"
    lake = fixture_work / "lake"
    if not manifest_path.is_file() or not lake.is_dir():
        raise ValueError("Reusable fixture must contain dataset-manifest.json and lake/.")
    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    tables = manifest.get("tables")
    if (
        not isinstance(tables, list)
        or len(tables) != len(TABLES)
        or {item.get("name") for item in tables} != set(TABLES)
    ):
        raise ValueError("Reusable fixture manifest does not describe the complete TPC-H Tiny table set.")
    for table in tables:
        files = table.get("files")
        if not isinstance(files, list) or not files:
            raise ValueError(f"Reusable fixture has no file manifest for {table.get('name')}.")
        for entry in files:
            relative = Path(entry["path"])
            expected_prefix = ("tpch-parity", table["name"])
            if relative.is_absolute() or ".." in relative.parts or relative.parts[:2] != expected_prefix:
                raise ValueError("Reusable fixture contains a non-relative data path.")
            data_path = (lake / relative).resolve()
            if not data_path.is_relative_to(lake.resolve()) or not data_path.is_file():
                raise ValueError("Reusable fixture data path is missing or escapes lake/.")
            if data_path.stat().st_size != entry.get("size_bytes"):
                raise ValueError(f"Reusable fixture file size changed: {entry['path']}.")
            digest = hashlib.sha256(data_path.read_bytes()).hexdigest()
            if digest != entry.get("sha256"):
                raise ValueError(f"Reusable fixture file digest changed: {entry['path']}.")
    return lake, manifest


def register_trino_fixture(trino_url: str, manifest: dict) -> None:
    """Register a previously exported immutable Parquet fixture in fresh Trino."""
    parsed = parity.local_endpoint(trino_url)
    options = {
        "host": parsed.hostname,
        "port": parsed.port,
        "http_scheme": parsed.scheme,
        "user": "local-tpch-fixture-reuse",
        "catalog": "lake",
        "schema": "tpch_parity",
        "request_timeout": 180,
    }
    with connect(**options) as connection:
        with connection.cursor() as cursor:
            cursor.execute(
                "CREATE SCHEMA lake.tpch_parity "
                "WITH (location = 'local:///qualification-lake/tpch-parity')"
            )
            for table in manifest["tables"]:
                definitions = ", ".join(
                    f'"{column["name"]}" {column["type"]}'
                    for column in table["logical_columns"]
                )
                cursor.execute(
                    f"CREATE TABLE lake.tpch_parity.{table['name']} ({definitions}) "
                    f"WITH (format = 'PARQUET', external_location = "
                    f"'local:///qualification-lake/tpch-parity/{table['name']}')"
                )
                cursor.fetchall()


def logical_columns_from_describe(table: str, describe_rows) -> list[dict[str, str]]:
    """Map Trino source SQL types onto the prefixed qualification column names."""
    if table not in TPCH_COLUMNS:
        raise ValueError(f"Unknown TPC-H table: {table}")
    source_types = {str(row[0]).lower(): str(row[1]).strip().lower()
                    for row in describe_rows if len(row) >= 2}
    expected_sources = [source for source, _target in TPCH_COLUMNS[table]]
    missing = [source for source in expected_sources if source not in source_types]
    if missing:
        raise ValueError(f"Trino DESCRIBE for {table} omitted columns: {', '.join(missing)}")
    return [{"name": target, "type": source_types[source]}
            for source, target in TPCH_COLUMNS[table]]


def q1_decimal_logical_columns(logical_columns: list[dict[str, str]]) -> list[dict[str, str]]:
    """Use official TPC-H DECIMAL(15,2) types for Q1's four exact measures."""
    found = {column["name"] for column in logical_columns}
    missing = sorted(set(Q1_DECIMAL_COLUMNS) - found)
    if missing:
        raise ValueError(f"Q1 decimal schema is missing fields: {', '.join(missing)}")
    return [
        {**column, "type": Q1_DECIMAL_COLUMNS.get(column["name"], column["type"])}
        for column in logical_columns
    ]


def tpch_projection(table: str, *, q1_decimal: bool = False) -> str:
    """Build a source projection, casting Q1 measures before Parquet export."""
    if table not in TPCH_COLUMNS:
        raise ValueError(f"Unknown TPC-H table: {table}")
    expressions = []
    for source, target in TPCH_COLUMNS[table]:
        quoted_source = f'"{source}"'
        quoted_target = f'"{target}"'
        if q1_decimal and table == "lineitem" and target in Q1_DECIMAL_COLUMNS:
            expression = f"CAST({quoted_source} AS DECIMAL(15, 2))"
        else:
            expression = quoted_source
        expressions.append(f"{expression} AS {quoted_target}")
    return ", ".join(expressions)


def create_table_sql(table: str, logical_columns: list[dict[str, str]]) -> tuple[str, str]:
    """Return DDL to replace auto-discovered metadata with explicit logical types."""
    if table not in TABLES or not logical_columns:
        raise ValueError(f"Invalid TPC-H table contract for {table}")
    expected = [target for _source, target in TPCH_COLUMNS[table]]
    if [column.get("name") for column in logical_columns] != expected:
        raise ValueError(f"Logical columns do not match the {table} TPC-H mapping")
    definitions = ", ".join(
        f'"{column["name"]}" {column["type"]}' for column in logical_columns
    )
    drop = f"DROP TABLE IF EXISTS kaveon.default.{table}"
    create = (
        f"CREATE TABLE kaveon.default.{table} ({definitions}) "
        f"WITH (location = '{table}', format = 'parquet')"
    )
    return drop, create


def start_trino(name: str, image: str, port: int, catalogs: Path, lake: Path) -> None:
    docker(
        "run", "--detach", "--name", name,
        "--cpus=2", "--memory=4g",
        "--publish", f"127.0.0.1:{port}:8080",
        "--volume", f"{catalogs.resolve()}:/etc/trino/catalog:ro",
        "--volume", f"{lake.resolve()}:/qualification-lake",
        image,
    )


def provision_parquet(trino_url: str, lake: Path, *, q1_decimal: bool = False) -> dict:
    lake_root = lake / "tpch-parity"
    lake_root.mkdir(parents=True, exist_ok=True)
    parsed = parity.local_endpoint(trino_url)
    options = {
        "host": parsed.hostname,
        "port": parsed.port,
        "http_scheme": parsed.scheme,
        "user": "local-tpch-fixture-export",
        "catalog": "lake",
        "schema": "tpch_parity",
        "request_timeout": 180,
    }
    logical_by_table: dict[str, list[dict[str, str]]] = {}
    with connect(**options) as connection:
        with connection.cursor() as cursor:
            cursor.execute("CREATE SCHEMA lake.tpch_parity WITH (location = 'local:///qualification-lake/tpch-parity')")
            for table in TABLES:
                cursor.execute(f"DESCRIBE tpch.tiny.{table}")
                logical_by_table[table] = logical_columns_from_describe(table, cursor.fetchall())
                if q1_decimal and table == "lineitem":
                    logical_by_table[table] = q1_decimal_logical_columns(logical_by_table[table])
                location = f"local:///qualification-lake/tpch-parity/{table}"
                projection = tpch_projection(table, q1_decimal=q1_decimal)
                cursor.execute(
                    f"CREATE TABLE lake.tpch_parity.{table} WITH "
                    f"(format = 'PARQUET', external_location = '{location}') "
                    f"AS SELECT {projection} FROM tpch.tiny.{table}"
                )

    manifest_tables = []
    import pyarrow.parquet as pq
    for table in TABLES:
        table_path = lake_root / table
        # Hive's local filesystem writer names files by query/task id without
        # a .parquet suffix; exclude only hidden/metadata markers.
        files = sorted(path for path in table_path.rglob("*")
                       if path.is_file() and not path.name.startswith((".", "_")))
        if not files:
            raise RuntimeError(f"Trino export created no Parquet data files for {table}")
        metadata = [pq.read_metadata(path) for path in files]
        manifest_tables.append({
            "name": table,
            "path": table_path.relative_to(lake).as_posix(),
            "files": [{"path": path.relative_to(lake).as_posix(),
                       "size_bytes": path.stat().st_size,
                       "sha256": hashlib.sha256(path.read_bytes()).hexdigest()} for path in files],
            "file_count": len(files),
            "size_bytes": sum(path.stat().st_size for path in files),
            "rows": sum(item.num_rows for item in metadata),
            "logical_columns": logical_by_table[table],
            "parquet_columns": [{"name": field.name, "type": str(field.type)}
                                for field in pq.read_schema(files[0])],
        })
    manifest = {
        "dataset_id": ("trino-tpch-tiny-decimal-q1-parquet-v1" if q1_decimal
                       else "trino-tpch-tiny-exported-parquet-v1"),
        "source": ("Trino tpch.tiny connector exported as Hive Parquet CTAS; Q1 measures "
                   "cast to the official DECIMAL(15,2) contract" if q1_decimal else
                   "Trino tpch.tiny connector exported as Hive Parquet CTAS"),
        "tables": manifest_tables,
    }
    manifest_path = lake / "dataset-manifest.json"
    manifest_path.write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
    return manifest


def start_kaveon(
    name: str,
    image: str,
    port: int,
    config: Path,
    data: Path,
    *,
    local_parallelism: int | None = None,
    exchange_partitions: int | None = None,
    network: str | None = None,
    coordinator_name: str | None = None,
    is_coordinator: bool = True,
    exchange_token: str | None = None,
    capture_partial_aggregates: bool = False,
) -> None:
    command = [
        "run", "--detach", "--name", name,
        "--cpus=2", "--memory=4g",
    ]
    if network:
        command.extend(["--network", network])
    if network and is_coordinator:
        command.extend(["--network-alias", coordinator_name or name])
    if is_coordinator:
        command.extend(["--publish", f"127.0.0.1:{port}:8080"])
    command.extend([
        "--volume", f"{config.resolve()}:/etc/kaveon/config.toml:ro",
        "--volume", f"{data.resolve()}:/data:ro",
        "--env", f"KAVEON_COORDINATOR={'true' if is_coordinator else 'false'}",
        "--env", "KAVEON_INSECURE_DEVELOPMENT=true",
        "--env", "KAVEON_DATA_DIR=/data",
        "--env", "KAVEON_CATALOG_DATABASE_PATH=/tmp/tpch-parity-catalog.db",
        "--env", "KAVEON_PLANNING_PHASE_TIMINGS=1",
        "--env", "RUST_BACKTRACE=1",
        "--env", "KAVEON_BIND_HOST=0.0.0.0",
        "--env", "KAVEON_HTTP_PORT=8080",
        "--env", f"KAVEON_NODE_ID={name}",
    ])
    if network and is_coordinator:
        # Workers contact the coordinator through Docker DNS, and coordinator
        # task placement must advertise that same routable endpoint rather
        # than localhost or the published host port.
        command.extend([
            "--env", f"KAVEON_DISCOVERY_URI=http://{coordinator_name or name}:8080",
            "--env", f"KAVEON_ADVERTISED_URI=http://{name}:8080",
        ])
    if not is_coordinator:
        command.extend([
            "--env", f"KAVEON_DISCOVERY_URI=http://{coordinator_name}:8080",
            "--env", f"KAVEON_ADVERTISED_URI=http://{name}:8080",
        ])
    if exchange_token:
        command.extend(["--env", f"KAVEON_EXCHANGE_TOKEN={exchange_token}"])
    if capture_partial_aggregates:
        # The pinned canonical Q5/Q9 plans put their PartialAggregate
        # exchange at stage 10. Capturing only that stage keeps diagnostics
        # bounded and avoids collecting intermediate join rows.
        command.extend(["--env", "KAVEON_DIAGNOSTIC_CAPTURE_STAGE_OUTPUTS=10"])
    if is_coordinator:
        command.extend(["--env", f"KAVEON_TRINO_PUBLIC_ORIGIN=http://127.0.0.1:{port}"])
    if local_parallelism is not None:
        command.extend(["--env", f"KAVEON_LOCAL_PARALLELISM={local_parallelism}"])
    if is_coordinator and exchange_partitions is not None:
        command.extend(["--env", f"KAVEON_EXCHANGE_PARTITIONS={exchange_partitions}"])
    command.append(image)
    docker(*command)


def register_kaveon_tables(kaveon_url: str, logical_by_table: dict[str, list[dict[str, str]]]) -> None:
    parsed = parity.local_endpoint(kaveon_url)
    with connect(host=parsed.hostname, port=parsed.port, http_scheme=parsed.scheme,
                 user="local-tpch-schema-registration", catalog="kaveon", schema="default",
                 request_timeout=60) as connection:
        with connection.cursor() as cursor:
            for table in TABLES:
                for statement in create_table_sql(table, logical_by_table[table]):
                    cursor.execute(statement)
                    cursor.fetchall()


def run(args) -> dict:
    if args.capture_partial_aggregates and args.workers != 2:
        raise ValueError("--capture-partial-aggregates requires --workers 2")
    if args.q1_decimal and select_queries(args.query) != select_queries(["Q1"]):
        raise ValueError("--q1-decimal is a focused Q1-only exactness fixture")
    if args.q1_decimal and args.reuse_fixture:
        raise ValueError("--q1-decimal cannot be combined with --reuse-fixture; reuse the decimal fixture directly.")
    run_id = uuid.uuid4().hex[:10]
    work = args.work_dir or ROOT / "tmp" / f"tpch-trino-parity-{run_id}"
    work = work.resolve()
    if work == Path(work.anchor) or not work.is_relative_to(ROOT / "tmp"):
        raise ValueError("The work directory must remain beneath the repository tmp/ directory.")
    work.mkdir(parents=True, exist_ok=False)
    if args.reuse_fixture:
        lake, manifest = load_reusable_fixture(args.reuse_fixture)
        if (
            manifest.get("dataset_id") == "trino-tpch-tiny-decimal-q1-parquet-v1"
            and select_queries(args.query) != select_queries(["Q1"])
        ):
            raise ValueError("The reused decimal fixture is limited to Q1.")
    else:
        lake = work / "lake"
        lake.mkdir()
    catalogs = work / "catalog"
    write_trino_catalogs(catalogs)
    trino_port, kaveon_port = available_port(), available_port()
    if trino_port == kaveon_port:
        kaveon_port = available_port()
    trino_name = f"kaveon-tpch-parity-trino-{run_id}"
    engine_name = f"kaveon-tpch-parity-engine-{run_id}"
    worker_names = [f"kaveon-tpch-parity-worker-{index}-{run_id}"
                    for index in range(1, args.workers + 1)]
    docker_network = f"kaveon-tpch-parity-net-{run_id}" if args.workers else None
    exchange_token = secrets.token_urlsafe(32) if args.workers else None
    created: list[str] = []
    try:
        for image in (args.trino_image, args.engine_image):
            docker("image", "inspect", image)
        if docker_network:
            docker("network", "create", docker_network)
        start_trino(trino_name, args.trino_image, trino_port, catalogs, lake)
        created.append(trino_name)
        trino_url = f"http://127.0.0.1:{trino_port}"
        wait_http(trino_url + "/v1/info")
        wait_trino_sql(trino_url)
        if args.reuse_fixture:
            register_trino_fixture(trino_url, manifest)
            kaveon_data = lake / "tpch-parity"
        else:
            manifest = provision_parquet(trino_url, lake, q1_decimal=args.q1_decimal)
            lake.resolve().relative_to(work.resolve())
            kaveon_data = work / "kaveon-data"
            kaveon_data.mkdir()
            for table in TABLES:
                source = lake / "tpch-parity" / table
                # Copy the exact exported bytes into Kaveon's /data root. Both
                # engines therefore read identical immutable Parquet files.
                shutil.copytree(source, kaveon_data / table)
        manifest_path = work / "dataset-manifest.json"
        manifest_path.write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
        query_file = write_query_file(work, args.query, args.queries)
        kaveon_port = available_port()
        start_kaveon(
            engine_name,
            args.engine_image,
            kaveon_port,
            ROOT / "engine" / "etc" / "coordinator.toml",
            kaveon_data,
            local_parallelism=args.local_parallelism,
            exchange_partitions=args.exchange_partitions,
            network=docker_network,
            coordinator_name=engine_name,
            is_coordinator=True,
            exchange_token=exchange_token,
            capture_partial_aggregates=args.capture_partial_aggregates,
        )
        created.append(engine_name)
        kaveon_url = f"http://127.0.0.1:{kaveon_port}"
        wait_http(kaveon_url + "/ready")
        for worker_index, worker_name in enumerate(worker_names, start=1):
            start_kaveon(
                worker_name,
                args.engine_image,
                0,
                ROOT / "engine" / "etc" / "worker.toml",
                kaveon_data,
                local_parallelism=args.local_parallelism,
                network=docker_network,
                coordinator_name=engine_name,
                is_coordinator=False,
                exchange_token=exchange_token,
                capture_partial_aggregates=args.capture_partial_aggregates,
            )
            created.append(worker_name)
        if args.workers:
            deadline = time.monotonic() + 90
            while time.monotonic() < deadline:
                try:
                    status = requests.get(kaveon_url + "/v1/cluster", timeout=3).json()
                    if status.get("active_workers") == args.workers:
                        break
                except (requests.RequestException, ValueError):
                    pass
                time.sleep(0.5)
            else:
                raise TimeoutError(f"Engine did not discover {args.workers} workers")
        register_kaveon_tables(kaveon_url, {
            table["name"]: table["logical_columns"] for table in manifest["tables"]
        })
        catalog_sync_started = time.monotonic() if args.workers else None
        namespace = argparse.Namespace(
            kaveon=parity.local_endpoint(kaveon_url),
            trino=parity.local_endpoint(trino_url),
            expected_reference_version=args.expected_reference_version,
            kaveon_catalog="kaveon", kaveon_schema="default",
            trino_catalog="lake", trino_schema="tpch_parity",
            trino_task_concurrency=args.trino_task_concurrency,
            reference_repeat_count=args.reference_repeat_count,
            kaveon_repeat_count=args.kaveon_repeat_count,
            explain=args.explain,
            kaveon_first=args.kaveon_first,
            queries=query_file, dataset_manifest=manifest_path,
            kaveon_token_env="KAVEON_TRINO_CLIENT_TOKEN",
            query_timeout_seconds=args.query_timeout_seconds,
        )
        report = parity.execute(namespace)
        # Let the first query exercise the coordinator-triggered catalog sync.
        # Waiting here before submitting SQL would allow heartbeat convergence
        # to hide whether query admission can bring workers up to date itself.
        catalog_sync_ms = (
            wait_catalog_sync(kaveon_url, args.workers)
            if args.workers else None
        )
        if catalog_sync_started is not None and catalog_sync_ms is not None:
            catalog_sync_ms = round((time.monotonic() - catalog_sync_started) * 1000)
        if report["passed"] != report["total"]:
            # Query errors returned to clients are deliberately concise. Keep
            # the matching disposable coordinator log beside this run's
            # immutable fixture so a failed differential is actionable.
            logs = docker("logs", engine_name, check=False)
            log_path = work / "kaveon-container.log"
            log_path.write_text(logs.stdout + logs.stderr, encoding="utf-8")
        report.update({
            "engine_image": args.engine_image,
            "engine_image_id": docker("image", "inspect", args.engine_image,
                                       "--format", "{{.Id}}").stdout.strip(),
            "trino_image": args.trino_image,
            "fixture_mode": (
                "q1_decimal_exact"
                if manifest.get("dataset_id") == "trino-tpch-tiny-decimal-q1-parquet-v1"
                else "canonical_tpch_tiny"
            ),
            "reused_fixture_from": str(args.reuse_fixture.resolve()) if args.reuse_fixture else None,
            "kaveon_local_parallelism": args.local_parallelism,
            "kaveon_exchange_partitions": args.exchange_partitions,
            "kaveon_workers": args.workers,
            "reference_repeat_count": args.reference_repeat_count,
            "kaveon_repeat_count": args.kaveon_repeat_count,
            "kaveon_catalog_sync_after_registration_ms": catalog_sync_ms,
            "qualification_scope": "distributed correctness only; not a resource-matched performance comparison"
            if args.workers else "single-coordinator exact-result comparison",
            "fixture_root": str(lake.resolve()),
            "kaveon_data_root": str(kaveon_data.resolve()),
            "docker_resources_removed": True,
        })
        if report["passed"] != report["total"]:
            report["engine_log_artifact"] = str(log_path.resolve())
        output = args.output or (work / "report.json")
        output = output.resolve()
        if not output.is_relative_to(ROOT / "tmp"):
            raise ValueError("The report output must remain beneath repository tmp/.")
        output.parent.mkdir(parents=True, exist_ok=True)
        output.write_text(json.dumps(report, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
        print(f"Report: {output}")
        print(f"Fixture: {lake.resolve()}")
        return report
    finally:
        for container in reversed(created):
            docker("rm", "--force", container, check=False)
        if docker_network:
            docker("network", "rm", docker_network, check=False)


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--engine-image", default=DEFAULT_ENGINE_IMAGE)
    parser.add_argument("--trino-image", default=DEFAULT_TRINO_IMAGE)
    parser.add_argument("--expected-reference-version", default="483")
    parser.add_argument("--trino-task-concurrency", type=int, default=1,
                        help="Set Trino task_concurrency for exact-result comparison (default: 1; does not guarantee deterministic floating aggregates).")
    parser.add_argument("--reference-repeat-count", type=int, default=1,
                        help="Repeat each Trino query for reference stability checks; >1 is correctness-only, not performance qualification.")
    parser.add_argument("--kaveon-repeat-count", type=int, default=1,
                        help="Repeat each Kaveon query for result stability checks; >1 is correctness-only, not performance qualification.")
    parser.add_argument("--query-timeout-seconds", type=int, default=120,
                        help="Per-request bound for this disposable local run (default: 120).")
    parser.add_argument("--local-parallelism", type=int,
                        help="Set KAVEON_LOCAL_PARALLELISM on the isolated Engine container.")
    parser.add_argument("--exchange-partitions", type=int, choices=range(1, 65),
                        help="Set the coordinator's aggregate exchange partition count.")
    parser.add_argument("--workers", type=int, choices=[0, 1, 2], default=0,
                        help="Run the Engine with one or two local Docker workers for correctness only; not a performance comparison.")
    parser.add_argument("--capture-partial-aggregates", action="store_true",
                        help="Include raw Partial Aggregate fragment rows in local task telemetry for Q5/Q9 diagnosis; requires --workers 2.")
    parser.add_argument("--query", action="append", metavar="Qn",
                        help="Run one canonical query (repeatable, e.g. --query Q2 --query Q21). Defaults to Q1–Q22.")
    parser.add_argument("--queries", type=Path, default=parity.QUERY_FILE,
                        help="Use a numbered read-only SQL corpus (default: the canonical TPC-H Q1–Q22 corpus).")
    parser.add_argument("--explain", action="append", metavar="Qn",
                        help="Capture both distributed plans for a selected query (repeatable; pair with --query when useful).")
    parser.add_argument("--kaveon-first", action="store_true",
                        help="Measure Kaveon before Trino; reverse the order for paired repeats.")
    parser.add_argument("--q1-decimal", action="store_true",
                        help="Cast Q1's TPC-H numeric measures to official DECIMAL(15,2) before export; requires --query Q1.")
    parser.add_argument("--reuse-fixture", type=Path,
                        help="Reuse a prior run directory beneath tmp/ after verifying its immutable fixture file hashes.")
    parser.add_argument("--work-dir", type=Path,
                        help="New directory beneath repo tmp/ (must not already exist).")
    parser.add_argument("--output", type=Path, help="Report path beneath repo tmp/.")
    args = parser.parse_args(argv)
    if args.local_parallelism is not None and args.local_parallelism < 1:
        parser.error("--local-parallelism must be a positive integer")
    if args.trino_task_concurrency < 1:
        parser.error("--trino-task-concurrency must be a positive integer")
    if args.reference_repeat_count < 1 or args.kaveon_repeat_count < 1:
        parser.error("--reference-repeat-count and --kaveon-repeat-count must be positive integers")
    try:
        report = run(args)
    except (OSError, subprocess.SubprocessError, requests.RequestException,
            RuntimeError, TimeoutError, ValueError, TrinoQueryError) as error:
        parser.error(str(error))
    return 0 if report["passed"] == report["total"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
