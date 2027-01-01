"""Publish only signature names and example queries to Studio."""
import argparse
import json
from pathlib import Path

HERE = Path(__file__).resolve().parent
OUTPUT = HERE.parents[1] / "studio/app/docs/engine/functions/examples.json"


def clock_examples():
    # Independent clocks need schema and statement-stability checks.
    # CURRENT_DATE is a SQL keyword and takes no parentheses in queries.
    yield "current_date() -> date", "SELECT CURRENT_DATE AS today"
    yield "now() -> timestamp(3) with time zone", "SELECT now() AS started_at"


def generated_values():
    # These are verified by range and uniqueness contracts, separately from
    # the fixture directory used for exact result comparisons.
    yield "uuid() -> uuid", "SELECT uuid() AS id"
    yield "objectid() -> objectid", "SELECT objectid() AS id"
    for name in ("rand", "random"):
        yield f"{name}() -> double", f"SELECT {name}() AS sample_value"
        for kind in ("tinyint", "smallint", "integer", "bigint"):
            for args in [(10,), (-5, 5)]:
                types = ", ".join([kind] * len(args))
                values = ", ".join(f"CAST({v} AS {kind})" for v in args)
                yield f"{name}({types}) -> {kind}", f"SELECT {name}({values}) AS sample_value"


def render():
    entries = dict(generated_values())
    entries.update(clock_examples())
    # Keep dialect-specific cases separate from the reference engine inventory.
    fixtures = HERE / "fixtures"
    for path in [*sorted(fixtures.glob("*-signatures.json")), fixtures / "bit-fields-tsql.json"]:
        for case in json.loads(path.read_text(encoding="utf-8")):
            if case.get("qualification_only"):
                continue
            name, sql = case["name"], case["sql"]
            if name in entries or not sql.startswith("SELECT "):
                raise ValueError(f"Review {name} in {path.name}")
            entries[name] = sql
    return json.dumps(dict(sorted(entries.items(), key=lambda pair: pair[0].lower())),
                      ensure_ascii=False, indent=2) + "\n"


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true")
    if parser.parse_args().check:
        if OUTPUT.read_text(encoding="utf-8") != render():
            raise SystemExit("Regenerate the reference with python benchmarks/sql/export_examples.py")
    else:
        OUTPUT.parent.mkdir(parents=True, exist_ok=True)
        OUTPUT.write_text(render(), encoding="utf-8")
