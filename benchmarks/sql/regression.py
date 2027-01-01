"""Check a new local SQL comparison against an earlier run of the same workload."""

import argparse
import json
from pathlib import Path

if __package__:
    from .compare import canonical_json, compare_outcomes, matches_expected_extension
else:
    from compare import canonical_json, compare_outcomes, matches_expected_extension


def index(report):
    if report["schema_version"] != 1:
        raise ValueError("Unsupported comparison report")
    rounds = report["rounds"]
    cases = report["cases"]
    if not cases or len(cases) != report["total"] or rounds < 1:
        raise ValueError("Missing comparison results")
    rows = {}
    statements = {}
    passed = 0
    for case in cases:
        name = case["name"]
        key = name, case["round"]
        if key in rows or not 1 <= case["round"] <= rounds:
            raise ValueError(f"Invalid or duplicate round for {name}")
        if statements.setdefault(name, case["sql"]) != case["sql"]:
            raise ValueError(f"SQL changed between rounds for {name}")
        exact = case["reference_stable"] is True and compare_outcomes(
            case["reference"], case["kaveon"]
        )
        extension = case["reference_stable"] is True and matches_expected_extension(
            case.get("extension_expectation", {}), case["reference"], case["kaveon"]
        )
        expected_outcome = "exact" if exact else "extension" if extension else "mismatch"
        if case["outcome"] != expected_outcome:
            raise ValueError(f"Inconsistent result for {name}")
        passed += exact
        rows[key] = case
    if len(statements) * rounds != len(rows) or passed != report["passed"]:
        raise ValueError("Incomplete rounds or inconsistent totals")
    return rows


def compare_reports(before, after):
    for field in ("reference", "client_version", "clients", "rounds"):
        if before[field] != after[field]:
            raise ValueError(f"Comparison settings changed: {field}")
    old, new = index(before), index(after)
    changes = {key: [] for key in (
        "missing", "sql_changed", "reference_changed", "regressed", "fixed",
        "still_different", "added_exact", "added_extension", "added_different",
    )}
    for key, prior in old.items():
        current = new.get(key)
        if current is None:
            category = "missing"
        elif current["sql"] != prior["sql"]:
            category = "sql_changed"
        elif canonical_json(current["reference"]) != canonical_json(prior["reference"]):
            category = "reference_changed"
        elif prior["outcome"] == "exact":
            if current["outcome"] == "exact":
                continue
            category = "regressed"
        elif prior["outcome"] == "extension":
            if current["outcome"] in ("extension", "exact"):
                continue
            category = "regressed"
        else:
            category = ("fixed" if current["outcome"] in ("exact", "extension")
                        else "still_different")
        changes[category].append(key)
    for key in sorted(new.keys() - old.keys()):
        category = {"exact": "added_exact", "extension": "added_extension"}.get(
            new[key]["outcome"], "added_different"
        )
        changes[category].append(key)
    return changes


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline", type=Path)
    parser.add_argument("candidate", type=Path)
    args = parser.parse_args()
    try:
        changes = compare_reports(*(json.loads(p.read_text(encoding="utf-8"))
                                    for p in (args.baseline, args.candidate)))
    except (ValueError, KeyError, TypeError, OSError) as exc:
        parser.error(str(exc))
    for category, keys in changes.items():
        print(f"{category}: {len(keys)}")
        if category != "added_exact":
            for name in sorted({name for name, _ in keys}):
                print(" ", name)
    return int(any(changes[k] for k in ("missing", "sql_changed", "reference_changed",
                                        "regressed", "added_different")))


if __name__ == "__main__":
    raise SystemExit(main())
