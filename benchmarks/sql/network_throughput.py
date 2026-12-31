"""Loopback IP membership throughput with per-query result and schema checks."""
import argparse
import json
from pathlib import Path
import statistics
import time

if __package__:
    from . import compare
else:
    import compare


def measure(candidate, reference):
    endpoints = {"candidate": candidate, "reference": reference}
    cases = []
    for size in (128, 10000):
        sql = (f"SELECT count(*) AS probe FROM UNNEST(sequence(1,{size})) t(x) "
               "WHERE contains('10.0.0.0/24', CAST(concat('10.0.0.',CAST(x%256 AS VARCHAR)) AS IPADDRESS))")
        expected = compare.run_query(reference, sql, kaveon=False)
        actual = compare.run_query(candidate, sql, kaveon=True)
        if expected.get("rows") != [[size]] or not compare.compare_outcomes(expected, actual):
            raise ValueError(f"Incorrect warmup for {sql}")
        for clients in (1, 8):
            samples = {key: [] for key in endpoints}
            count = clients * 4
            for iteration in range(6):
                for key in list(endpoints)[::1 if iteration % 2 == 0 else -1]:
                    start = time.perf_counter()
                    results = compare.run_batch(endpoints[key], [{"sql": sql}] * count,
                                                clients, kaveon=key == "candidate")
                    elapsed = time.perf_counter() - start
                    if len(results) != count or any(
                        not compare.compare_outcomes(expected, result) for result in results
                    ):
                        raise ValueError(f"Incorrect batch from {key} for {sql}")
                    samples[key].append(count / elapsed)
            cases.append({
                "sql": sql, "clients": clients, "per_batch": count, "exact": True,
                "qps": samples, "median": {k: statistics.median(v) for k, v in samples.items()},
            })
    return cases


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
