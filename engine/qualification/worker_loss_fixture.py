"""Materialize the deterministic local Parquet lake for worker-loss qualification.

Run this before starting the isolated Compose topology. It refuses an occupied
coordinator port before creating files or invoking any Docker command.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import sys
from typing import Any

try:
    from .docker_worker_loss import (
        DEFAULT_WORKER_LOSS_PORT,
        GateRefused,
        assert_runtime_roots_clean,
        ensure_loopback_port_available,
        isolated_root,
    )
except ImportError:  # direct script execution from the repository root
    from docker_worker_loss import (
        DEFAULT_WORKER_LOSS_PORT,
        GateRefused,
        assert_runtime_roots_clean,
        ensure_loopback_port_available,
        isolated_root,
    )


ROOT = Path(__file__).resolve().parents[2]
DEFAULT_OUTPUT = isolated_root() / "lake" / "worker-loss-fixture"
ROWS_PER_FILE = 4096
FILE_COUNT = 4
TABLE_LOCATION = "worker-loss/events"
REGISTER_LOCATION = "worker-loss-fixture/worker-loss/events"
TABLE_NAME = "worker_loss_events"
QUERY = (
    "SELECT SUM(a.amount * b.amount) AS total FROM worker_loss_events a "
    "CROSS JOIN worker_loss_events b"
)
PROBE_QUERY = "SELECT COUNT(*) AS rows FROM worker_loss_events"


def _sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def _manifest_for(root: Path) -> dict[str, Any]:
    files = []
    for index in range(FILE_COUNT):
        path = root / TABLE_LOCATION / f"part-{index:05}.parquet"
        if not path.is_file():
            raise GateRefused(f"Worker-loss fixture file is missing: {path.name}")
        files.append({
            "path": path.relative_to(root).as_posix(),
            "rows": ROWS_PER_FILE,
            "bytes": path.stat().st_size,
            "sha256": _sha256(path),
        })
    total_rows = ROWS_PER_FILE * FILE_COUNT
    amount_sum = sum((row % 97) + 1 for row in range(total_rows))
    return {
        "schema_version": 1,
        "generator": "engine/qualification/worker_loss_fixture.py",
        "table": {
            "catalog_schema": "default",
            "name": TABLE_NAME,
            "location": REGISTER_LOCATION,
            "format": "parquet",
            "rows": total_rows,
            "columns": [
                {"name": "id", "type": "BIGINT"},
                {"name": "region", "type": "VARCHAR"},
                {"name": "amount", "type": "BIGINT"},
            ],
            "files": files,
        },
        "registration_sql": (
            f"CREATE TABLE {TABLE_NAME} (id BIGINT, region VARCHAR, amount BIGINT) "
            f"WITH (location = '{REGISTER_LOCATION}', format = 'parquet')"
        ),
        "query": {
            "sql": QUERY,
            "columns": [{"name": "total", "type": "bigint"}],
            "rows": [[amount_sum * amount_sum]],
        },
        "probe": {
            "sql": PROBE_QUERY,
            "columns": [{"name": "rows", "type": "bigint"}],
            "rows": [[total_rows]],
        },
    }


def materialize(output: Path) -> dict[str, Any]:
    """Create or verify the immutable four-file fixture at ``output``."""
    import pyarrow as pa
    import pyarrow.parquet as pq

    table_root = output / TABLE_LOCATION
    expected_paths = [table_root / f"part-{index:05}.parquet" for index in range(FILE_COUNT)]
    if output.exists():
        existing_files = sorted(path for path in output.rglob("*") if path.is_file())
        if not set(existing_files).issubset(set(expected_paths + [output / "manifest.json"])):
            raise GateRefused("Fixture output is non-empty and differs from the worker-loss fixture")
    table_root.mkdir(parents=True, exist_ok=True)

    for index, path in enumerate(expected_paths):
        start = index * ROWS_PER_FILE
        ids = list(range(start, start + ROWS_PER_FILE))
        table = pa.table({
            "id": pa.array(ids, type=pa.int64()),
            "region": pa.array(["east" if row % 2 else "west" for row in ids], type=pa.string()),
            "amount": pa.array([(row % 97) + 1 for row in ids], type=pa.int64()),
        })
        if path.exists():
            if pq.read_table(path).to_pylist() != table.to_pylist():
                raise GateRefused(f"Existing fixture differs from deterministic rows: {path.name}")
        else:
            pq.write_table(
                table,
                path,
                compression="NONE",
                version="2.6",
                row_group_size=ROWS_PER_FILE,
                use_dictionary=False,
                write_statistics=True,
                store_schema=True,
            )

    manifest = _manifest_for(output)
    manifest_path = output / "manifest.json"
    encoded = json.dumps(manifest, indent=2, sort_keys=True) + "\n"
    if manifest_path.exists():
        if manifest_path.read_text(encoding="utf-8") != encoded:
            raise GateRefused("Existing fixture manifest does not match its Parquet files")
    else:
        manifest_path.write_text(encoded, encoding="utf-8", newline="\n")
    return manifest


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--port",
        type=int,
        default=int(os.environ.get("KAVEON_WORKER_LOSS_PORT", DEFAULT_WORKER_LOSS_PORT)),
        help="Loopback coordinator port to reserve for isolated Compose (default: 18087)",
    )
    parser.add_argument("--output", type=Path, default=DEFAULT_OUTPUT)
    args = parser.parse_args(argv)
    try:
        ensure_loopback_port_available(args.port)
        assert_runtime_roots_clean()
        manifest = materialize(args.output)
    except (GateRefused, OSError, ValueError) as error:
        print(f"worker-loss fixture refused: {error}", file=sys.stderr)
        return 2
    print(
        f"fixture={args.output / 'manifest.json'} rows={manifest['table']['rows']} "
        f"files={len(manifest['table']['files'])} port={args.port}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
