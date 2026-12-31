"""Local nondeterministic checks. These never contribute to exact row parity."""
import argparse
import json
from pathlib import Path

if __package__:
    from . import compare
else:
    import compare

COUNT = 256
WIDTHS = {"tinyint": 8, "smallint": 16, "integer": 32, "bigint": 64}


def probes():
    for name in ("rand", "random"):
        yield (name, "double", ""), f"{name}()", 0, 1
        for kind, width in WIDTHS.items():
            limit = 1 << (width - 1)
            high = f"CAST({limit - 1} AS {kind})"
            low = f"CAST({-limit} AS {kind})"
            yield (name, kind, kind), f"{name}({high})", 0, limit - 1
            yield (name, kind, f"{kind}, {kind}"), f"{name}({low}, {high})", -limit, limit - 1


def valid(result, kind, low, high):
    rows = result.get("rows", [])
    columns = result.get("columns", [])
    expected = float if kind == "double" else int
    return (len(columns) == 1 and columns[0]["type"] == kind and len(rows) == COUNT
            and all(len(row) == 1 and type(row[0]) is expected and low <= row[0] < high
                    for row in rows)
            and len({row[0] for row in rows}) > 1)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--kaveon", required=True, type=compare.local_endpoint)
    parser.add_argument("--trino", required=True, type=compare.local_endpoint)
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()
    version = compare.verify_reference_version(args.trino)
    catalog = compare.run_query(args.trino, "SHOW FUNCTIONS", kaveon=False)
    found = {tuple(row[:3]) for row in catalog["rows"] if row[0] in ("rand", "random")}
    if found != {signature for signature, *_ in probes()}:
        raise ValueError("Reference overloads changed")
    checks = {}
    values = ",".join(f"({i})" for i in range(COUNT))
    for (name, kind, inputs), expr, low, high in probes():
        sql = f"SELECT {expr} AS probe FROM (VALUES {values}) AS t(k)"
        ref = compare.run_query(args.trino, sql, kaveon=False)
        actual = compare.run_query(args.kaveon, sql, kaveon=True)
        checks[f"{name}({inputs}) -> {kind}"] = (
            valid(ref, kind, low, high) and valid(actual, kind, low, high)
            and ref["columns"] == actual["columns"])
    report = {"reference": version, "samples_per_signature": COUNT, "invariants": checks}
    args.output.write_text(json.dumps(report, indent=2), encoding="utf-8")
    print(f"{sum(checks.values())}/{len(checks)} random contracts passed")
    return int(not all(checks.values()))


if __name__ == "__main__":
    raise SystemExit(main())
