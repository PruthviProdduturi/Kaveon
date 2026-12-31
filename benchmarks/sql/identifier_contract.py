"""Check generated identifiers under concurrency with result caching left at defaults."""
import argparse
import base64
from concurrent.futures import ThreadPoolExecutor
import json
from pathlib import Path
from uuid import UUID

if __package__:
    from . import compare
else:
    import compare


def measure(origin):
    sql = "SELECT uuid() AS u, objectid() AS oid FROM UNNEST(sequence(1, 128)) t(x)"
    # Identical requests, without the benchmark client's usual cache bypass.
    with ThreadPoolExecutor(max_workers=8) as pool:
        results = list(pool.map(lambda _: compare.run_query(origin, sql, kaveon=False), range(16)))
    uuids, ids = set(), set()
    for result in results:
        if len(result.get("rows", [])) != 128:
            raise ValueError(f"Incorrect batch: {list(result)}")
        if [c["type"] for c in result["columns"]] != ["uuid", "ObjectId"]:
            raise ValueError(f"Unexpected schema: {result['columns']}")
        for u, oid in result["rows"]:
            parsed = UUID(u["uuid"])
            raw = base64.b64decode(oid, validate=True)
            if parsed.version != 4 or len(raw) != 12:
                raise ValueError("Malformed identifier")
            uuids.add(parsed)
            ids.add(raw)
    if len(uuids) != 2048 or len(ids) != 2048:
        raise ValueError(f"Repeated identifiers: {len(uuids)} UUIDs, {len(ids)} ObjectIds")
    return {"columns": results[0]["columns"], "unique_uuid": len(uuids), "unique_objectid": len(ids)}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--kaveon", required=True, type=compare.local_endpoint)
    parser.add_argument("--trino", required=True, type=compare.local_endpoint)
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()
    version = compare.verify_reference_version(args.trino)
    reference = measure(args.trino)
    candidate = measure(args.kaveon)
    if reference != candidate:
        raise ValueError("Generated identifier schemas differ")
    args.output.write_text(json.dumps({"version": version, "reference": reference,
                                        "candidate": candidate}, indent=2), encoding="utf-8")


if __name__ == "__main__":
    main()
