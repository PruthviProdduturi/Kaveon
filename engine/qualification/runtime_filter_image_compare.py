"""Alternating same-image switch comparison for the sparse local Delta join filter."""

import argparse
from datetime import datetime, timezone
import json
from pathlib import Path
import statistics
import subprocess
import sys

from same_files import SCAN_TELEMETRY_FIELDS, RUNTIME_FILTER_JOIN_QUERIES


def scan_totals(telemetry):
    scans = telemetry.get("scans") if isinstance(telemetry, dict) else None
    scans = scans if isinstance(scans, list) else []
    totals = {}
    for field in SCAN_TELEMETRY_FIELDS:
        values = [
            scan.get(field)
            for scan in scans
            if isinstance(scan, dict) and isinstance(scan.get(field), (int, float))
        ]
        if values:
            totals[field] = sum(values)
    return totals


def docker_image_id(image):
    inspected = json.loads(subprocess.check_output(
        ["docker", "image", "inspect", image], text=True,
    ))
    if not inspected or not inspected[0].get("Id"):
        raise RuntimeError(f"could not resolve immutable image ID for {image}")
    return inspected[0]["Id"]


def run_case(*, image, runtime_filters, suite, rows, customers, run_id, output, capture_plans):
    root = Path(__file__).resolve().parents[2]
    same_files = Path(__file__).with_name("same_files.py")
    command = [
        sys.executable, str(same_files),
        "--docker-image", image,
        "--rows", str(rows),
        "--customers", str(customers),
        "--suite", suite,
        "--query-id", "runtime_filter_join_pair",
        "--include-runtime-filter-join",
        "--local-hash-join-runtime-filters", runtime_filters,
        "--workers", "0",
        "--local-parallelism", "4",
        "--warmups", "1",
        "--repetitions", "1",
        "--output", str(output),
    ]
    if run_id is not None:
        command.extend(["--dataset-run", run_id])
    if capture_plans:
        command.append("--capture-plans")
    subprocess.check_call(command, cwd=root)
    report_path = output / "report.json"
    report = json.loads(report_path.read_text(encoding="utf-8"))
    if report.get("versions", {}).get("trino", "").lower().find("483") < 0:
        raise RuntimeError("the paired benchmark requires the Trino 483 reference")
    cases = report.get("cases", [])
    if len(cases) != 1 or cases[0].get("name") != "runtime_filter_join":
        raise RuntimeError("the runner did not execute the isolated runtime_filter_join query")
    case = cases[0]
    if case.get("direct_exact_comparison", {}).get("passed") is not True:
        raise RuntimeError("same-files result or schema check failed")
    if len(case.get("kaveon_ms", [])) != 1:
        raise RuntimeError("expected exactly one measured Kaveon execution per alternating round")
    if report.get("local_hash_join_runtime_filters") != runtime_filters:
        raise RuntimeError("runner report does not match the requested local HashJoin filter switch")
    applied = scan_totals(case.get("kaveon_telemetry")).get("runtime_filters_applied", 0)
    if runtime_filters == "on" and applied < 1:
        raise RuntimeError("filter-on execution did not report an applied scan runtime filter")
    if runtime_filters == "off" and applied != 0:
        raise RuntimeError("filter-off execution still reported an applied scan runtime filter")
    return report, case


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--image", required=True, help="one immutable image used for both filter switch states")
    parser.add_argument("--rows", type=int, default=5_000_000)
    parser.add_argument("--customers", type=int, default=10_000)
    parser.add_argument("--repetitions", type=int, default=5)
    parser.add_argument("--dataset-run", help="reuse an existing run_<12 lowercase hex> fixture")
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    if min(args.rows, args.customers, args.repetitions) < 1:
        parser.error("rows, customers and repetitions must be positive")
    if args.rows < args.customers:
        parser.error("rows must be >= customers so every generated dimension key is exercised")

    image_id = docker_image_id(args.image)

    output = args.output.resolve()
    runs_dir = output / "runs"
    runs_dir.mkdir(parents=True, exist_ok=True)
    run_id = args.dataset_run
    raw = {"off": [], "on": []}
    plan_by_toggle = {}
    if run_id is None:
        seed, seed_case = run_case(
            image=args.image,
            runtime_filters="off",
            suite="extended",
            rows=args.rows,
            customers=args.customers,
            run_id=None,
            output=runs_dir / "fixture-seed",
            capture_plans=False,
        )
        run_id = seed["run"]
        if seed_case.get("result_rows") is None:
            raise RuntimeError("fixture seed did not finish its exact query check")

    # Alternate the feature switch while holding the executable image, SQL,
    # data snapshot and resource limits fixed. Each invocation has one warmup
    # and one measured execution under the same container caps.
    order = ("off", "on")
    for repetition in range(args.repetitions):
        round_order = order if repetition % 2 == 0 else tuple(reversed(order))
        for runtime_filters in round_order:
            report, case = run_case(
                image=args.image,
                runtime_filters=runtime_filters,
                suite="extended",
                rows=args.rows,
                customers=args.customers,
                run_id=run_id,
                output=runs_dir / f"{repetition + 1:02d}-{runtime_filters}",
                capture_plans=True,
            )
            raw[runtime_filters].append({
                "repetition": repetition + 1,
                "order": [*round_order],
                "kaveon_ms": case["kaveon_ms"][0],
                "trino_ms": case["trino_ms"][0],
                "result_rows": case.get("result_rows"),
                "result_sha256": case.get("result_sha256"),
                "direct_exact_comparison": case.get("direct_exact_comparison"),
                "scan_totals": scan_totals(case.get("kaveon_telemetry")),
                "kaveon_telemetry": case.get("kaveon_telemetry"),
                "kaveon_plan": case.get("plans", {}).get("kaveon"),
                "trino_plan": case.get("plans", {}).get("trino"),
                "runtime_limits": report.get("kaveon_runtime_limits"),
                "report": str((runs_dir / f"{repetition + 1:02d}-{runtime_filters}" / "report.json")),
                "image_id": report.get("docker_image"),
                "runtime_filters": runtime_filters,
                "trino_version": report.get("versions", {}).get("trino"),
            })
            if report.get("docker_image") != image_id:
                raise RuntimeError("filter toggle run did not execute the same resolved immutable image")
            if repetition == 0:
                plan_by_toggle[runtime_filters] = raw[runtime_filters][-1]["kaveon_plan"]

    all_hashes = {
        entry["result_sha256"]
        for image_runs in raw.values()
        for entry in image_runs
    }
    all_schema = [
        entry["direct_exact_comparison"]["schema_comparison"]["kaveon_columns"]
        for image_runs in raw.values()
        for entry in image_runs
    ]
    exact_pair_match = len(all_hashes) == 1 and all(schema == all_schema[0] for schema in all_schema)
    if not exact_pair_match:
        raise RuntimeError("filter-on and filter-off executions did not return identical exact results/schema")

    medians = {
        toggle: statistics.median(entry["kaveon_ms"] for entry in measurements)
        for toggle, measurements in raw.items()
    }
    scan_fields = sorted({
        field
        for measurements in raw.values()
        for entry in measurements
        for field in entry["scan_totals"]
    })
    median_scans = {
        toggle: {
            field: statistics.median(
                entry["scan_totals"].get(field, 0) for entry in measurements
            )
            for field in scan_fields
        }
        for toggle, measurements in raw.items()
    }
    report = {
        "state": "complete",
        "created_at": datetime.now(timezone.utc).isoformat(),
        "fixture_run": run_id,
        "fixture": {
            "fact_rows": args.rows,
            "dimension_rows": min(args.customers, args.rows),
            "selected_dimension_keys": ((min(args.customers, args.rows) - 1) // 997) + 1,
            "layout": "sorted contiguous customer_id blocks in Delta fact Parquet",
            "predicate": "dimension.segment = 1, where customer_id % 997 = 0",
            "join_key_literal_predicate": False,
        },
        "query": RUNTIME_FILTER_JOIN_QUERIES["runtime_filter_join"],
        "configuration": {
            "trino": "483 (checked by every same_files invocation)",
            "workers": 0,
            "local_parallelism": 4,
            "cpu_per_container": 4,
            "memory_per_container_bytes": 8 * 1024**3,
            "warmups_per_toggle_per_repetition": 1,
            "measured_repetitions_per_toggle": args.repetitions,
            "order": "alternates filter-off-first and filter-on-first",
            "local_hash_join_runtime_filters": "explicit off/on; product default is on",
            "result_cache": False,
        },
        "image": {"reference": args.image, "immutable_id": image_id},
        "exact_result_and_schema_match": exact_pair_match,
        "result_sha256": next(iter(all_hashes)),
        "result_rows": raw["off"][0]["result_rows"],
        "median_kaveon_ms": medians,
        "filter_on_speedup": medians["off"] / medians["on"] if medians["on"] else None,
        "median_scan_totals": median_scans,
        "plans": plan_by_toggle,
        "raw": raw,
        "interpretation": (
            "This same-image A/B changes only KAVEON_LOCAL_HASH_JOIN_RUNTIME_FILTERS. The on run "
            "reports a scan runtime filter while the off run reports zero applications; both have the "
            "same result hash/schema. Compare row-group pruning and scan rows alongside elapsed time."
        ),
    }
    output.mkdir(parents=True, exist_ok=True)
    (output / "report.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print(json.dumps({
        "report": str(output / "report.json"),
        "fixture_run": run_id,
        "exact_result_and_schema_match": exact_pair_match,
        "median_kaveon_ms": medians,
        "filter_on_speedup": report["filter_on_speedup"],
        "median_scan_totals": median_scans,
    }, indent=2))


if __name__ == "__main__":
    main()
