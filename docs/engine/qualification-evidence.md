# Engine qualification evidence

## Work AKS candidate snapshot — 2026-11-28

This candidate was built from a dirty working tree based on source revision
`a400e675d38778323748b15402b8cdfe451e349b`, published to the Work ACR, and
deployed as Helm release revision 12. The immutable image was
`sha256:6745722fccd1d6a004488a3811902344feeb95dbd046b3d3c73e2e4ddc80aeb1`.
The Engine coordinator and both workers became Ready on that digest.

| Area | Recorded result | Boundary |
|---|---|---|
| SQL semantics | 86/86 exact cases, including schema, values, and normalized error identity. Fixture SHA-256: `ce242405135733a147f50317635dfde85c15cf0e313ee286007a9e710d3eee54`. | Pinned inline SQL corpus; not complete SQL compatibility. |
| Live ADLS read | `OpenSource.covid.country_latest` returned 240 rows. | One read through the configured Work deployment identity; identity rotation, writes, and storage-fault recovery remain unqualified. |
| Distributed 504M scan | `SUM(actions)` returned `8446646720` in 21.142 seconds. The scan stage read and emitted 504,000,000 rows from 126 files and completed eight tasks across both workers; the final stage had one task. | One execution against the live ADLS table, reading 494,294,351 remote bytes. Not a matched performance comparison or an SLO. |
| Release build | `cargo build -p kaveon-server --release --locked` passed for the source used to build the image. | Does not substitute for the full workspace release test and lint gates. |

The complete machine-readable SQL differential is retained locally at
`docs/qualification/trino-sql-parity-aks-work-2026-11-28.json`. That directory
is intentionally excluded from Git. The public page records the case count,
fixture fingerprint, image digest, and workload result so this evidence is
traceable without publishing deployment credentials or internal endpoints.

This is a candidate deployment snapshot, not a clean release qualification:
the working tree was dirty, the 504M measurement was one run, and the AKS
Trino benchmark StatefulSets were scaled to zero. A performance claim still
requires repeated matched runs with equivalent data, worker resources, cache
state, and query settings.

## Previous published snapshot — 2026-11-22

This historical release evidence qualifies the declared local Docker scope and
the exact image below. It does not qualify later source changes or cloud
production behavior.

| Area | Recorded result | Boundary |
|---|---|---|
| Source revision | `a736e3b85e68a49a6a52bd505e2acfde46c35738` | The image tag is the source commit; later source changes are not covered. |
| Rust release checks | Format, release Clippy, locked release build, and workspace release tests passed; 2,417 test entries were discovered and non-ignored tests passed. | Recorded source revision and local release build. |
| Distributed correctness | Two-worker Docker smoke passed 12/12 exact cases over 500,000 rows, with distributed stages observed. | Recorded image, worker topology, and fixture set. |
| Failure and cleanup | Worker-loss retry returned the exact join result and cleaned exchange data. Pressure/cancellation checks passed. A bounded soak ran 231 queries over 50.25 seconds. | Local Docker; not evidence of cloud node/disk failure or sustained production load. |
| Storage | Release storage suite passed 158 tests; 3 Azurite-only tests were explicitly ignored. | Local release suite; live identity, ADLS fault, and S3 qualification are separate. |
| Published image | `kaveon-engine:a736e3b85e68a49a6a52bd505e2acfde46c35738` — `sha256:7d54c7bc2081e36efcceadc3f777e293e89b9bc74173a005a462d096d128c38d` | The ACR image from the recorded release workflow. Later source requires a new build and evidence. |

## Still unqualified

- Live storage access, conditional writes, identity rotation, and fault recovery on each target cloud deployment.
- Sustained mixed workloads, larger worker counts, high-skew joins and aggregates, and disk-exhaustion recovery.
- Multi-coordinator catalog consistency, backup/restore, and rolling upgrade/rollback.
- Broader SQL semantics, type/function combinations, and published workload-scale performance targets.

The recorded local release commands were:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --release -- -D warnings
cargo build --workspace --release --locked
cargo test --workspace --release --locked -- --test-threads=1
```

Distributed Docker, worker-loss, pressure, storage, and soak evidence must be reproduced using the same fixture, image digest, topology, and runner settings recorded by the release process.
