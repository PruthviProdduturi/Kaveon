"""Generate additional dense and sparse vector comparisons as JSON on stdout.

Run python benchmarks/sql/vector_batches.py > vector-batches.json and pass
the resulting file to compare.py with --fixture. Every row uses the same
coordinates for its dense and sparse forms. The two overloads can round
differently, so each is checked against its own reference result.
"""

import json
import random


def cases():
    rng = random.Random(42)
    for size in (3, 8, 32):
        def vector():
            return [rng.randint(-16, 16) for _ in range(size)]

        rows = ",".join(f"({i},ARRAY{vector()},ARRAY{vector()})" for i in range(60))
        keys = "ARRAY[" + ",".join(f"'k{i}'" for i in range(size)) + "]"
        for mode, args in (("dense", "a,b"), ("sparse", f"MAP({keys},a),MAP({keys},b)")):
            yield {
                "name": f"seeded {mode} {size}",
                "sql": (
                    f"SELECT cosine_similarity({args}) AS sim,cosine_distance({args}) AS dist"
                    f" FROM (VALUES {rows}) t(i,a,b) ORDER BY i"
                ),
            }


if __name__ == "__main__":
    print(json.dumps(list(cases()), indent=2))
