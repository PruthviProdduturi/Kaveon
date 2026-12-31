"""Serial loopback map latency with separate full-output verification."""
import argparse
import json
from pathlib import Path
import statistics
import time

if __package__:
    from . import compare
else:
    import compare


def workload():
    for function in ("transform_keys", "transform_values"):
        for size in (128, 2048):
            seq = f"sequence(1,{size})"
            expression = f"{function}(map({seq},{seq}),(k,v) -> k + v)"
            yield function, size, expression


def measure(candidate, reference):
    results = {}
    for function, size, expression in workload():
        query = f"SELECT cardinality({expression}) AS probe"
        samples = {"kaveon": [], "reference": []}
        for iteration in range(7):
            # Alternate submission order to reduce systematic first-run bias.
            for name in list(samples)[::1 if iteration % 2 == 0 else -1]:
                is_candidate = name == "kaveon"
                start = time.perf_counter_ns()
                result = compare.run_query(candidate if is_candidate else reference,
                                           query, kaveon=is_candidate)
                elapsed = (time.perf_counter_ns() - start) / 1_000_000
                if result.get("rows") != [[size]]:
                    raise ValueError(f"Incorrect cardinality from {name} for {query}")
                samples[name].append(elapsed)
        full = f"SELECT {expression} AS probe"
        expected = compare.run_query(reference, full, kaveon=False)
        actual = compare.run_query(candidate, full, kaveon=True)
        if not expected.get("rows") or not compare.compare_outcomes(expected, actual):
            raise ValueError(f"Full map or schema mismatch for {full}")
        results[f"{function} {size}"] = {
            "sql": query, "full_result_verified": True, "samples_ms": samples,
            "median_after_first_ms": {
                name: statistics.median(values[1:]) for name, values in samples.items()
            },
        }
    return results


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--kaveon", required=True, type=compare.local_endpoint)
    parser.add_argument("--trino", required=True, type=compare.local_endpoint)
    parser.add_argument("--kaveon-binary", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()
    report = {
        "reference": compare.verify_reference_version(args.trino),
        "binary_sha256": compare.sha256_file(args.kaveon_binary),
        "cases": measure(args.kaveon, args.trino),
    }
    args.output.write_text(json.dumps(report, indent=2), encoding="utf-8")


if __name__ == "__main__":
    main()
