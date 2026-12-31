# SQL comparison suite

Run these checks from the repository root with a local Engine and a local Trino 483 coordinator. Install the Python dependencies from `engine/qualification/trino-client-requirements.txt`. Both tools accept loopback endpoints only. Use an isolated development instance without production credentials.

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
New-Item -ItemType Directory -Force engine/audit | Out-Null
python benchmarks/sql/compare.py @endpoints @fixtures --clients 8 --rounds 3 --signature-coverage --kaveon-binary engine/target/debug/kaveon-server.exe --output engine/audit/comparison.json
```

A matching signature example covers one expression. It does not establish complete SQL semantics, scalability or a latency advantage. Inspect every difference, including internal errors from the reference.

## Random functions

```powershell
python benchmarks/sql/random_contract.py @endpoints --output engine/audit/random-contract.json
```

Each overload produces 256 samples per engine. The check requires matching column metadata, the expected row count, values inside the half-open interval and more than one distinct value. It cannot establish uniformity or independence. These checks stay separate from exact comparisons. The deterministic suite covers singleton ranges, nulls and invalid arguments.

## Map transformations

With the same endpoints and binary, run the serial loopback comparison.

```powershell
python benchmarks/sql/map_latency.py @endpoints --kaveon-binary engine/target/debug/kaveon-server.exe --output engine/audit/map-latency.json
```

Each query builds a map, transforms its keys or values and returns the entry count. The timer includes the client round trip. Seven samples alternate engine order. The median excludes the first sample, which does not establish a cold start. A separate untimed query verifies the complete transformed map and schema. The report is written only if all checks pass.
