"""A/B the local Parquet read buffer on the same 504M Delta snapshot and image."""

import argparse
from datetime import datetime, timezone
import json
from pathlib import Path
import statistics
import subprocess
import sys

from scale_504m import (
    DEFAULT_LOCAL_PARQUET_BUFFER_CAPACITY,
    LOCAL_PARQUET_BUFFER_CAPACITY_CHOICES,
)


FIXED_CAPACITY = (8_192, 16_384, 24_576, 32_768, 65_536)
FIXED_QUERY = "sum_by_country"
EXPECTED_TRINO = "483"
EXPECTED_ROWS = 504_000_000


def image_id(reference: str) -> str:
    inspected = json.loads(subprocess.check_output(
        ["docker", "image", "inspect", reference], text=True,
    ))
    if not inspected or not inspected[0].get("Id"):
        raise RuntimeError(f"could not resolve immutable Kaveon image ID for {reference}")
    return inspected[0]["Id"]


def measured_resource_sample(query: dict, engine: str) -> dict:
    samples = query.get("resource_samples", {}).get(engine, [])
    measured = [sample for sample in samples if sample.get("phase") == "measured"]
    if len(measured) != 1:
        raise RuntimeError(f"expected one measured {engine} resource sample; got {len(measured)}")
    return measured[0]


def run_once(*, args, capacity: int, output: Path, expected_image: str) -> dict:
    script = Path(__file__).with_name("scale_504m.py")
    command = [
        sys.executable, str(script),
        "--docker-image", args.docker_image,
        "--query-id", FIXED_QUERY,
        "--warmups", "1",
        "--repetitions", "1",
        "--local-parallelism", "4",
        "--local-delta-parallel-readers", "2",
        "--delta-batch-size", "8192",
        "--local-parquet-buffer-capacity", str(capacity),
        "--output", str(output),
    ]
    if args.delta_table:
        command.extend(["--delta-table", str(args.delta_table)])
    if args.data_root:
        command.extend(["--data-root", str(args.data_root)])
    if args.fixture:
        command.extend(["--fixture", str(args.fixture)])
    subprocess.check_call(command, cwd=Path(__file__).resolve().parents[2])

    report_path = output / "report.json"
    report = json.loads(report_path.read_text(encoding="utf-8"))
    if report.get("state") != "complete":
        raise RuntimeError(f"incomplete scale report at {report_path}")
    if report.get("versions", {}).get("trino") != EXPECTED_TRINO:
        raise RuntimeError("the matched buffer comparison requires Trino 483")
    if report.get("images", {}).get("kaveon_runtime_image_id") != expected_image:
        raise RuntimeError("Kaveon image changed during the same-image buffer comparison")
    snapshot = report.get("data_snapshot", {})
    if snapshot.get("active_rows_from_footers") != EXPECTED_ROWS:
        raise RuntimeError("the active Delta snapshot is not the 504M-row fixture")
    scan_config = report.get("scan_configuration", {})
    if (
        scan_config.get("delta_batch_size_rows") != 8_192
        or scan_config.get("local_parallelism") != 4
        or scan_config.get("local_delta_parallel_readers_requested") != 2
        or scan_config.get("local_delta_parallel_aggregation") is not False
        or scan_config.get("local_parquet_buffer_capacity_bytes") != capacity
    ):
        raise RuntimeError("a fixed scan setting differed from the planned comparison")
    queries = report.get("query_results", [])
    if len(queries) != 1 or queries[0].get("id") != FIXED_QUERY:
        raise RuntimeError("expected only the matched sum_by_country query")
    query = queries[0]
    if query.get("passed") is not True or query.get("exact_rows") is not True or query.get("schema_match") is not True:
        raise RuntimeError("exact Trino result/schema preflight failed")
    for engine in ("kaveon", "trino"):
        warm = query.get("warm_samples_ms", {}).get(engine, [])
        if len(warm) != 1:
            raise RuntimeError(f"expected one measured {engine} timing; got {len(warm)}")
    kaveon = query["initial"]["kaveon"]
    trino = query["initial"]["trino"]
    if kaveon.get("rows_sha256") != trino.get("rows_sha256"):
        raise RuntimeError("exact result hashes differ between Kaveon and Trino 483")
    if kaveon.get("schema") != trino.get("schema"):
        raise RuntimeError("exact ordered schemas differ between Kaveon and Trino 483")
    telemetry = query.get("telemetry_sample", {})
    scans = telemetry.get("scans", [])
    if len(scans) != 1:
        raise RuntimeError("expected one scan telemetry record")
    scan = scans[0]
    if scan.get("row_groups_considered") != 756 or scan.get("row_groups_read") != 756:
        raise RuntimeError(f"unexpected row-group selection for the full scan: {scan}")
    if scan.get("rows_emitted") != EXPECTED_ROWS:
        raise RuntimeError("Kaveon did not scan all 504M rows")
    return {
        "capacity_bytes": capacity,
        "run_id": report.get("run_id"),
        "image_id": report["images"]["kaveon_runtime_image_id"],
        "snapshot": {
            "version": snapshot.get("version"),
            "active_file_manifest_sha256": snapshot.get("active_file_manifest_sha256"),
            "log_manifest_sha256": snapshot.get("log_manifest_sha256"),
            "active_rows_from_footers": snapshot.get("active_rows_from_footers"),
        },
        "result_sha256": kaveon["rows_sha256"],
        "schema": kaveon["schema"],
        "kaveon_ms": query["warm_samples_ms"]["kaveon"][0],
        "trino_ms": query["warm_samples_ms"]["trino"][0],
        "kaveon_resources": measured_resource_sample(query, "kaveon"),
        "trino_resources": measured_resource_sample(query, "trino"),
        "scan": scan,
        "report": str(report_path),
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--docker-image", required=True, help="one immutable Kaveon image for both capacities")
    parser.add_argument("--repetitions", type=int, default=5)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--delta-table", type=Path)
    parser.add_argument("--data-root", type=Path)
    parser.add_argument("--fixture", type=Path)
    args = parser.parse_args()
    if args.repetitions < 1:
        parser.error("repetitions must be positive")
    if DEFAULT_LOCAL_PARQUET_BUFFER_CAPACITY not in LOCAL_PARQUET_BUFFER_CAPACITY_CHOICES:
        parser.error("the scale runner default must remain one of the bounded comparison capacities")

    expected_image = image_id(args.docker_image)
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=True)
    runs_dir = output / "runs"
    runs_dir.mkdir(parents=True, exist_ok=True)
    measurements = {str(capacity): [] for capacity in FIXED_CAPACITY}
    snapshot_identity = None
    result_identity = None

    for repetition in range(args.repetitions):
        order = FIXED_CAPACITY if repetition % 2 == 0 else tuple(reversed(FIXED_CAPACITY))
        for capacity in order:
            measured = run_once(
                args=args,
                capacity=capacity,
                output=runs_dir / f"{repetition + 1:02d}-{capacity}",
                expected_image=expected_image,
            )
            identity = (
                measured["snapshot"]["version"],
                measured["snapshot"]["active_file_manifest_sha256"],
                measured["snapshot"]["log_manifest_sha256"],
            )
            if snapshot_identity is None:
                snapshot_identity = identity
                result_identity = (measured["result_sha256"], measured["schema"])
            elif identity != snapshot_identity:
                raise RuntimeError("the repeated measurements did not use the same Delta snapshot")
            elif (measured["result_sha256"], measured["schema"]) != result_identity:
                raise RuntimeError("result hash/schema changed across buffer capacities or repetitions")
            measurements[str(capacity)].append({
                "repetition": repetition + 1,
                "order": list(order),
                **measured,
            })

    medians = {
        capacity: statistics.median(run["kaveon_ms"] for run in runs)
        for capacity, runs in measurements.items()
    }
    report = {
        "state": "complete",
        "created_at_utc": datetime.now(timezone.utc).isoformat(),
        "scope": "Same-image local 504M Delta read-buffer experiment; not cloud evidence or an engine-wide claim.",
        "image": {"reference": args.docker_image, "immutable_id": expected_image},
        "query_id": FIXED_QUERY,
        "configuration": {
            "trino_reference": EXPECTED_TRINO,
            "batch_size_rows": 8_192,
            "reader_cap": 2,
            "local_parallelism": 4,
            "parallel_aggregation": False,
            "cpu_per_engine": 4,
            "memory_per_engine_bytes": 8 * 1024**3,
            "warmups_per_run": 1,
            "measured_repetitions_per_capacity": args.repetitions,
            "order": "rotates the first capacity across 8 KiB, 16 KiB, 24 KiB, 32 KiB, and 64 KiB",
            "capacities_bytes": list(FIXED_CAPACITY),
        },
        "exact_result_and_schema_match": True,
        "result_sha256": result_identity[0],
        "schema": result_identity[1],
        "median_kaveon_ms": medians,
        "buffer_speedup_vs_8192": {
            capacity: medians["8192"] / duration if duration else None
            for capacity, duration in medians.items()
        },
        "larger_buffer_speedup": medians["8192"] / medians["65536"] if medians["65536"] else None,
        "32k_buffer_speedup": medians["8192"] / medians["32768"] if medians["32768"] else None,
        "raw": measurements,
    }
    (output / "report.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print(json.dumps({
        "report": str(output / "report.json"),
        "exact_result_and_schema_match": True,
        "result_sha256": report["result_sha256"],
        "median_kaveon_ms": medians,
        "larger_buffer_speedup": report["larger_buffer_speedup"],
        "32k_buffer_speedup": report["32k_buffer_speedup"],
    }, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
