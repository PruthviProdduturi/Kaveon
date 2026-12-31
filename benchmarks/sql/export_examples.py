"""Publish only signature names and example queries to Studio."""
import argparse
import json
from pathlib import Path

HERE = Path(__file__).resolve().parent
OUTPUT = HERE.parents[1] / "studio/app/docs/engine/functions/examples.json"


def render():
    entries = {}
    for path in sorted((HERE / "fixtures").glob("*-signatures.json")):
        for case in json.loads(path.read_text(encoding="utf-8")):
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
