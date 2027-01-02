# SQL comparison suite

Run these checks from the repository root with a local Engine and a local Trino 483 coordinator. Install the Python dependencies from `engine/qualification/trino-client-requirements.txt`. Both tools accept loopback endpoints only. Use an isolated development instance without production credentials.

Before starting Kaveon, set `KAVEON_TRINO_PUBLIC_ORIGIN` to the same loopback origin you will pass with `--kaveon` (for example, `http://127.0.0.1:18891`). The harness sends one `SELECT 1` preflight and fails immediately if Kaveon's `infoUri`, `nextUri` or `partialCancelUri` advertises a different origin. This avoids following a stale default such as `http://localhost:8080` and misreporting the resulting client error as SQL incompatibility.

## Deterministic cases

This PowerShell command runs every populated fixture three times, including the signature examples. Supply the actual path to the running binary for reproducible reports.

```powershell
$endpoints = @('--kaveon', 'http://127.0.0.1:18891', '--trino', 'http://127.0.0.1:18080')
$fixtures = foreach ($file in Get-ChildItem benchmarks/sql/fixtures/*.json | Sort-Object Name) {
    if ((Get-Content $file.FullName -Raw | ConvertFrom-Json).Count -gt 0) {
        '--fixture'
        $file.FullName
    }
}
New-Item -ItemType Directory -Force out/benchmarks/sql | Out-Null
python benchmarks/sql/compare.py @endpoints @fixtures --clients 8 --rounds 3 --signature-coverage --kaveon-binary engine/target/debug/kaveon-server.exe --output out/benchmarks/sql/comparison.json
```

A matching signature example covers one expression. It does not establish complete SQL semantics, scalability or a latency advantage. Inspect every difference, including internal errors from the reference.

An explicitly declared Kaveon-only overload may use `expected_reference_error`,
`expected_kaveon_type` and `expected` in its fixture. The runner checks the
reference error identity and Kaveon's result type/value on every round, then
reports it as an extension instead of an exact match. Extensions remain
separate from exact parity counts; an undeclared difference still fails the
comparison command.

## Compare runs

Keep the earlier JSON file when you expand the fixtures. To check two runs with the same reference version, client version, concurrency and round count, run

```powershell
python benchmarks/sql/regression.py out/benchmarks/sql/baseline.json out/benchmarks/sql/comparison.json
```

Counts include each round. Missing examples, changed SQL or reference responses, new mismatches and regressions fail this check. Existing differences remain visible. Use the full comparison for exact parity.

## Random functions

```powershell
python benchmarks/sql/random_contract.py @endpoints --output out/benchmarks/sql/random-contract.json
```

Each overload produces 256 samples per engine. The check requires matching column metadata, the expected row count, values inside the half-open interval and more than one distinct value. It cannot establish uniformity or independence. These checks stay separate from exact comparisons. The deterministic suite covers singleton ranges, nulls and invalid arguments.

## Map transformations

With the same endpoints and binary, run the serial loopback comparison.

```powershell
python benchmarks/sql/map_latency.py @endpoints --kaveon-binary engine/target/debug/kaveon-server.exe --output out/benchmarks/sql/map-latency.json
```

Each query builds a map, transforms its keys or values and returns the entry count. The timer includes the client round trip. Seven samples alternate engine order. The median excludes the first sample, which does not establish a cold start. A separate untimed query verifies the complete transformed map and schema. The report is written only if all checks pass.

## Spatial point comparisons

The spatial fixtures exercise point geometry through the SQL client. Run them separately using the loopback endpoints above.

```powershell
python benchmarks/sql/compare.py @endpoints --fixture benchmarks/sql/fixtures/spatial-signatures.json --fixture benchmarks/sql/fixtures/spatial-edges.json --clients 8 --rounds 3 --output out/benchmarks/sql/points.json
```

The third argument of `ST_Point` selects an overload. An integer supplies a spatial reference identifier (SRID). A double supplies elevation. The four-argument form carries both. This query makes the distinction visible.

Nondeterministic `rand` and `random` overloads, `uuid()`, and `objectid()` use type, format, range, and uniqueness contracts rather than exact row parity. For a loopback HTTP Engine, pass its local bearer token through `KAVEON_TRINO_CLIENT_TOKEN`; the harness sends it only to a loopback endpoint. HTTPS endpoints use the Trino client JWT authentication path.

`--signature-coverage` runs those contracts automatically and counts them as invariant-qualified signatures alongside the checked-in exact and invariant probes. Run the separate command below when you only need these checks.

```powershell
$env:KAVEON_TRINO_CLIENT_TOKEN = '<local Engine bearer token>'
python benchmarks/sql/random_contract.py --kaveon http://127.0.0.1:8081 --trino http://127.0.0.1:18080 --output engine/audit/random-contract.json
```

The report records per-signature failures with sanitized client errors and type/range diagnostics. Each successful contract samples 256 values.

```sql
SELECT ST_AsEWKT(ST_Point(1, 2, 4326)) AS with_srid,
       ST_AsEWKT(ST_Point(1, 2, 3e0)) AS with_z,
       ST_AsEWKT(ST_Point(1, 2, 3e0, 4326)) AS with_both
```

Raw point display uses XY coordinates. The fixtures check elevation and SRID separately through accessors and extended text and binary formats. Distance uses planar XY coordinates in the supplied units. Matching an SRID does not reproject coordinates or convert degrees into metres.

The examples cover points only. A signature that accepts geometry also needs independent tests for lines, polygons and collections before any broader compatibility claim. Spherical geography, measure coordinates (M and ZM) and distributed spatial joins remain outside this suite.

## Spherical geography

The geography fixtures compare points on a sphere, planar point area, and point GeoJSON conversion. The following expressions describe the same trip and use different units and argument orders.

```sql
SELECT great_circle_distance(0, 0, 0, 1) AS kilometres,
       ST_Distance(to_spherical_geography(ST_Point(0, 0)),
                   to_spherical_geography(ST_Point(1, 0))) AS metres
```

The scalar accepts latitude followed by longitude for each location. Point construction uses longitude followed by latitude. Converting a planar point checks coordinate bounds. The conversion does not reproject a coordinate system. GeoJSON parsing and explicit conversion from planar geometry have separate validation rules.

```powershell
python benchmarks/sql/compare.py @endpoints --fixture benchmarks/sql/fixtures/geography-signatures.json --fixture benchmarks/sql/fixtures/geography-edges.json --fixture benchmarks/sql/fixtures/geography-precision.json --clients 8 --rounds 3 --output out/benchmarks/sql/geography.json
```

The precision fixture includes 384 coordinate pairs in 12 batches. Each pair produces both distances. To regenerate the coordinates, seed Python's `random.Random` with 483 for the first 128 pairs and 987654 for the next 256. For each pair draw two successive latitude and longitude pairs using inclusive integer bounds of ±900000 and ±1800000 respectively, then divide by 10000. A single differing coordinate result fails the entire batch. Inspect the ordered rows in the report to locate the difference. No floating-point tolerance is applied.

This suite does not qualify spherical polygon area or line length. It checks the errors from calling those operations on points.

## Distribution functions

Run the signature examples, scalar edge cases and independent precision batches together.

```powershell
python benchmarks/sql/compare.py @endpoints --fixture benchmarks/sql/fixtures/distribution-signatures.json --fixture benchmarks/sql/fixtures/distribution-edges.json --fixture benchmarks/sql/fixtures/distribution-precision.json --clients 8 --rounds 3 --kaveon-binary engine/target/debug/kaveon-server.exe --output out/benchmarks/sql/distributions.json
```

Each precision batch returns 25 ordered rows with six double results per row. One unequal value fails the entire batch. Use the saved rows to check the magnitude and location of any difference. The target is exact equality, including the sign of zero.

To reproduce the inputs, initialize Python's `random.Random(91837)` once. For each of 100 rows, use inclusive `randint` draws in the following order.

| Argument | Integer range | Divisor |
| --- | --- | --- |
| Beta shape a | 5 to 500 | 10 |
| Beta shape b | 5 to 500 | 10 |
| Standardized value | −900 to 900 | 100 |
| Probability | 1 to 9999 | 10000 |
| Degrees of freedom | 10 to 1200 | 10 |

Use fixed-point literals with the number of fractional digits indicated by the divisor. Restart row numbering at zero in each batch.

## IP membership throughput

With the loopback endpoints above and result caching disabled, run

```powershell
python benchmarks/sql/network_throughput.py @endpoints --kaveon-binary engine/target/debug/kaveon-server.exe --output out/benchmarks/sql/network.json
```

The probe casts generated IPv4 strings and counts matches in a single subnet.
After checking the count and schema, it alternates engine order across six batches
at one and eight clients for 128 and 10,000 rows. Each batch checks every response.
The median includes client and transport overhead. Keep build profiles, resource
limits and host placement comparable before drawing performance conclusions.

## Generated identifiers

Run the deterministic identifier fixtures with the SQL suite above. Run the
following separate contract for generated values, with the same endpoints.

```powershell
python benchmarks/sql/identifier_contract.py @endpoints --output out/benchmarks/sql/identifiers.json
```

Sixteen identical requests at eight clients leave result caching at its default.
Each engine must return 2,048 distinct version 4 UUIDs and 2,048 distinct
12-byte ObjectIds with matching column metadata. The contract checks freshness
within the sample. Random outputs do not contribute to the exact-result count.
