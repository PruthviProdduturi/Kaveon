"""Local nondeterministic checks. These never contribute to exact row parity."""
import argparse
import json
import os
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


def failure_reason(result, kind, low, high):
    """Return a sanitized reason when a random-value contract does not hold."""
    for key in ("error", "client_http_error", "client_protocol_error", "client_failure"):
        if key in result:
            error = result[key]
            if isinstance(error, dict):
                name = error.get("name", key)
                status = error.get("status")
                code = error.get("code")
                suffix = f" HTTP {status}" if status is not None else ""
                suffix += f" code {code}" if code is not None else ""
                return f"{name}{suffix}"
            return key
    if valid(result, kind, low, high):
        return None
    columns = result.get("columns", [])
    rows = result.get("rows", [])
    if len(columns) != 1:
        return f"expected one result column, received {len(columns)}"
    if columns[0].get("type") != kind:
        return f"expected {kind} result type, received {columns[0].get('type')}"
    if len(rows) != COUNT:
        return f"expected {COUNT} rows, received {len(rows)}"
    if any(len(row) != 1 or type(row[0]) is not (float if kind == "double" else int)
           or not low <= row[0] < high for row in rows):
        return f"value outside expected [{low}, {high}) contract"
    return "sample did not contain more than one distinct value"


def run_contracts(kaveon, trino, token=None, reference_version=None, catalog_rows=None):
    """Run all supported nondeterministic overload contracts and return evidence."""
    version = reference_version or compare.verify_reference_version(trino)
    if catalog_rows is None:
        catalog = compare.run_query(trino, "SHOW FUNCTIONS", kaveon=False)
        catalog_rows = catalog.get("rows", [])
    found = {tuple(row[:3]) for row in catalog_rows if row[0] in ("rand", "random")}
    if found != {signature for signature, *_ in probes()}:
        raise ValueError("Reference overloads changed")
    checks = {}
    failures = {}
    values = ",".join(f"({i})" for i in range(COUNT))
    for (name, kind, inputs), expr, low, high in probes():
        sql = f"SELECT {expr} AS probe FROM (VALUES {values}) AS t(k)"
        ref = compare.run_query(trino, sql, kaveon=False)
        actual = compare.run_query(kaveon, sql, kaveon=True, token=token)
        signature = f"{name}({inputs}) -> {kind}"
        checks[signature] = (
            valid(ref, kind, low, high) and valid(actual, kind, low, high)
            and ref["columns"] == actual["columns"])
        if not checks[signature]:
            failures[signature] = {
                "reference": failure_reason(ref, kind, low, high),
                "kaveon": failure_reason(actual, kind, low, high),
            }
    return {"reference": version, "samples_per_signature": COUNT,
            "invariants": checks, "failures": failures}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--kaveon", required=True, type=compare.local_endpoint)
    parser.add_argument("--trino", required=True, type=compare.local_endpoint)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--kaveon-token-env", default="KAVEON_TRINO_CLIENT_TOKEN")
    args = parser.parse_args()
    token = os.environ.get(args.kaveon_token_env)
    report = run_contracts(args.kaveon, args.trino, token=token)
    args.output.write_text(json.dumps(report, indent=2), encoding="utf-8")
    checks, failures = report["invariants"], report["failures"]
    print(f"{sum(checks.values())}/{len(checks)} random contracts passed")
    for signature, reasons in failures.items():
        print(f"FAIL {signature}: Trino: {reasons['reference']}; Kaveon: {reasons['kaveon']}")
    return int(not all(checks.values()))


if __name__ == "__main__":
    raise SystemExit(main())
