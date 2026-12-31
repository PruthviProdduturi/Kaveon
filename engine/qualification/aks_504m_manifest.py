"""Build an identity-checked manifest for the existing 504M-row Delta snapshot.

This only reads a local mirror to calculate deterministic expected results. It
does not upload data or launch either query engine. The AKS runner later HEAD-
verifies every source object with its workload identity before measuring queries.
"""
from __future__ import annotations

import argparse
import base64
from datetime import datetime, timezone
import hashlib
import json
from pathlib import Path, PurePosixPath
import sys

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
sys.path.insert(0, str(HERE))
import scale_504m as scale  # noqa: E402
from manifest_integrity import manifest_payload_sha256 as compute_manifest_payload_sha256  # noqa: E402
from aks_504m_policy import SCALE_504M_POLICY  # noqa: E402

DEFAULT_DELTA = ROOT / "data/adls-mirror/opensource/kaveon/kaveon_product/kaveon_events_enriched_typed"
DEFAULT_DATA_ROOT = ROOT / "data/adls-mirror/opensource"
DEFAULT_FIXTURE = HERE / "fixtures/scale-suite.json"


def file_hashes(path: Path) -> tuple[str, str, int]:
    sha = hashlib.sha256()
    md5 = hashlib.md5(usedforsecurity=False)
    size = 0
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            sha.update(chunk)
            md5.update(chunk)
            size += len(chunk)
    return sha.hexdigest(), base64.b64encode(md5.digest()).decode("ascii"), size


def safe_relative(value: str, field: str) -> str:
    path = PurePosixPath(value)
    if path.is_absolute() or not path.parts or any(part in {"", ".", ".."} for part in path.parts):
        raise ValueError(f"{field} must be a normalized relative object path")
    return path.as_posix()


def kaveon_type(sql_type: str) -> str:
    mapping = {
        "BIGINT": "Int64", "INTEGER": "Int32", "VARCHAR": "Utf8",
        "DATE": "Date32", "BOOLEAN": "Boolean", "DOUBLE": "Float64",
    }
    try:
        return mapping[sql_type.upper()]
    except KeyError as error:
        raise ValueError(f"Unsupported 504M catalog type: {sql_type}") from error


def selected_queries(query_ids: list[str], fixture_path: Path) -> dict[str, str]:
    fixture = json.loads(fixture_path.read_text(encoding="utf-8"))
    statements = {item["id"]: item["sql"] for item in fixture["statements"]}
    statements["count_distinct_user_id"] = (
        "SELECT COUNT(DISTINCT user_id) AS distinct_users "
        "FROM usage.kaveon_events_enriched"
    )
    if len(set(query_ids)) != len(query_ids):
        raise ValueError("query IDs must be unique")
    unknown = [name for name in query_ids if name not in statements]
    if unknown:
        raise ValueError(f"Unknown 504M query IDs: {', '.join(unknown)}")
    return {name: statements[name] for name in query_ids}


def expected_results(root: Path, snapshot: dict, queries: dict[str, str]) -> dict[str, dict]:
    import duckdb

    paths = [str((root / PurePosixPath(item["path"])).resolve(strict=True)) for item in snapshot["files"]]
    parquet_list = "[" + ", ".join("'" + path.replace("'", "''") + "'" for path in paths) + "]"
    connection = duckdb.connect()
    try:
        connection.execute("CREATE SCHEMA usage")
        connection.execute(
            "CREATE VIEW usage.kaveon_events_enriched AS "
            f"SELECT * FROM read_parquet({parquet_list})"
        )
        expected = {}
        for name, sql in queries.items():
            rows = [scale.normalize_value(row) for row in connection.execute(sql).fetchall()]
            payload = json.dumps(rows, separators=(",", ":"), allow_nan=False).encode("utf-8")
            expected[name] = {
                "sql": sql,
                "result_rows": len(rows),
                "result_sha256": hashlib.sha256(payload).hexdigest(),
            }
        return expected
    finally:
        connection.close()


def build_manifest(*, delta_table: Path, data_root: Path, account: str, container: str,
                   prefix: str, table_location: str, query_ids: list[str], fixture_path: Path = DEFAULT_FIXTURE,
                   expected_rows: int = scale.TARGET_ROWS) -> dict:
    table_root = delta_table.resolve(strict=True)
    source_root = data_root.resolve(strict=True)
    if not table_root.is_relative_to(source_root):
        raise ValueError(f"Delta table must be under --data-root: {source_root}")
    if not account or not container:
        raise ValueError("storage account and container are required")
    storage_prefix = safe_relative(prefix, "--prefix")
    table_location = safe_relative(table_location, "table location")

    snapshot = scale.delta_snapshot(table_root)
    if snapshot["version"] != snapshot["latest_version"]:
        raise ValueError("manifest generation requires the latest active Delta snapshot")
    if snapshot["active_rows_from_footers"] != expected_rows:
        raise ValueError(
            f"Expected exactly {expected_rows:,} active rows; "
            f"found {snapshot['active_rows_from_footers']:,}"
        )
    columns = scale.read_schema(table_root, snapshot)
    queries = selected_queries(query_ids, fixture_path)
    query_results = expected_results(table_root, snapshot, queries)

    object_prefix = f"{storage_prefix}/{table_location}"
    objects = []
    for entry in snapshot["log_manifest"]:
        path = table_root / "_delta_log" / entry["name"]
        sha, md5, size = file_hashes(path)
        if sha != entry["sha256"]:
            raise ValueError(f"Delta log changed during manifest generation: {entry['name']}")
        objects.append({"path": f"{object_prefix}/_delta_log/{entry['name']}",
                        "sha256": sha, "content_md5": md5, "bytes": size,
                        "parquet_data": False, "delta_log": True})
    for entry in snapshot["files"]:
        path = table_root / PurePosixPath(entry["path"])
        sha, md5, size = file_hashes(path)
        if size != entry["size_bytes"]:
            raise ValueError(f"Delta data file changed during manifest generation: {entry['path']}")
        objects.append({"path": f"{object_prefix}/{entry['path']}",
                        "sha256": sha, "content_md5": md5, "bytes": size,
                        "parquet_data": True, "delta_log": False})

    corpus_hash = hashlib.sha256(
        json.dumps(queries, sort_keys=True, separators=(",", ":")).encode("utf-8")
    ).hexdigest()
    document = {
        "schema_version": 1,
        "created_at": datetime.now(timezone.utc).isoformat(),
        "generator": "engine/qualification/aks_504m_manifest.py",
        "workload": "existing-504m-delta",
        "benchmark_policy": {
            **SCALE_504M_POLICY,
            "first_sample_label": "first-after-engine-activation; storage-cache state is not guaranteed cold",
        },
        "dataset": {
            "kind": "delta_504m",
            "rows": snapshot["active_rows_from_footers"],
            "account": account,
            "container": container,
            "prefix": storage_prefix,
            "delta_version": snapshot["version"],
            "active_file_count": snapshot["active_file_count"],
            "active_bytes": snapshot["active_bytes"],
            "active_file_manifest_sha256": snapshot["active_file_manifest_sha256"],
            "log_manifest_sha256": snapshot["log_manifest_sha256"],
            "table": {
                "name": "kaveon_events_enriched",
                "location": table_location,
                "format": "Delta",
                "schema": "usage",
                "columns": [
                    {"name": column["name"], "sql_type": column["sql_type"],
                     "data_type": kaveon_type(column["sql_type"]), "nullable": True}
                    for column in columns
                ],
            },
            "objects": objects,
        },
        "query_corpus": {"name": "scale-suite-504m", "sha256": corpus_hash,
                         "queries": query_results},
    }
    document["manifest_payload_sha256"] = compute_manifest_payload_sha256(document)
    return document


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--delta-table", type=Path, default=DEFAULT_DELTA)
    parser.add_argument("--data-root", type=Path, default=DEFAULT_DATA_ROOT)
    parser.add_argument("--account", required=True, help="ADLS storage account hosting the same snapshot")
    parser.add_argument("--container", required=True, help="ADLS container hosting the same snapshot")
    parser.add_argument("--prefix", required=True, help="Cloud object prefix containing the table directory")
    parser.add_argument("--table-location", help="Table directory relative to --prefix (defaults to local table directory name)")
    parser.add_argument("--fixture", type=Path, default=DEFAULT_FIXTURE)
    parser.add_argument("--query-id", action="append", dest="query_ids",
                        help="Scale-suite query ID; repeat to select. Defaults to scale_504m.DEFAULT_QUERY_IDS.")
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    try:
        manifest = build_manifest(
            delta_table=args.delta_table, data_root=args.data_root,
            account=args.account, container=args.container, prefix=args.prefix,
            table_location=args.table_location or args.delta_table.name,
            query_ids=args.query_ids or scale.DEFAULT_QUERY_IDS,
            fixture_path=args.fixture,
        )
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8", newline="\n")
        print(f"manifest={args.output}; rows={manifest['dataset']['rows']:,}; "
              f"active_files={manifest['dataset']['active_file_count']}; "
              f"objects={len(manifest['dataset']['objects'])}; queries={len(manifest['query_corpus']['queries'])}")
        return 0
    except Exception as error:
        print(f"FAIL: {type(error).__name__}: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
