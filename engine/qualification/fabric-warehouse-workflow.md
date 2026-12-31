# Fabric Warehouse qualification workflow

This plan defines the evidence needed before making a Fabric Warehouse compatibility or transactional-workflow claim. It is for an explicitly authorized, disposable Fabric **Warehouse** and isolated Kaveon qualification deployment. It does not cover a Fabric Lakehouse SQL analytics endpoint, which has different write behavior.

## Evidence today

- The six frozen read probes are in `docs/qualification/engine-trino-fabric-review-2026-11-25.json`. `docs/qualification/fabric-warehouse-2026-11-26/compare_live.py` can compare them against a live Warehouse using `KAVEON_FABRIC_ODBC_CONNECTION`; it captures ordered values, names, mapped types, and decimal precision/scale where exposed. It does not qualify nullability, errors, transactions, or cost.
- `engine/qualification/fixtures/tsql-read-compatibility-corpus-2026-10-28.json` is a much broader parser/planner inventory. Its `planner_qualified` label does not mean live Fabric result parity.
- `docs/qualification/fabric-warehouse-2026-11-26/local_transaction_recovery.py` exercises Kaveon product-record durability and restart recovery only. Kaveon transactions are bounded to product records under `kaveon.product`; arbitrary user-table and lake-table DML are rejected. This is not a common general-purpose table target that can currently be run unchanged on Fabric and Kaveon.
- No live Fabric reference receipt or Fabric transaction workflow is present. Any new live run must say so explicitly; local expected-value tests are not a substitute.

## Safety and reproducibility preflight

1. Obtain an approved, disposable Fabric Warehouse and a Kaveon qualification endpoint. Do not use a production Warehouse or production Kaveon catalog. Use synthetic values only.
2. Generate a unique run ID and dedicated scratch schema/table names from it. Place a recognizable run marker in the scratch objects. The workflow may drop only the exact objects it created; retain the receipt even if cleanup fails. Never use broad database cleanup.
3. Keep the ODBC connection string in `KAVEON_FABRIC_ODBC_CONNECTION` or a secret manager. Do not put credentials, tokens, customer data, or full connection strings in command lines, logs, or receipts. First execute the read-only gate. Enable writes only with an explicit `--allow-disposable-warehouse-writes` gate in the eventual workflow runner.
4. Pin the Kaveon source revision and immutable image digest, Fabric Warehouse identity and declared region/capacity, Microsoft ODBC driver and DBMS versions, `pyodbc` version, client version, fixture digests, session options, and run timestamps. Separate operator-declared capacity metadata from provider-observed capacity metrics.
5. Save raw receipts under ignored `tmp/` while investigating. Promote only a sanitized summary and artifact links to qualification evidence after all runs finish. A receipt must distinguish `local`, `live Fabric`, and `live Kaveon` observations.

## Gate 1: exact read outputs, schema, and errors

Run the existing six-case live comparison first:

```powershell
$env:KAVEON_FABRIC_ODBC_CONNECTION = '<secret supplied through approved local secret handling>'
python docs/qualification/fabric-warehouse-2026-11-26/compare_live.py `
  --kaveon-url http://127.0.0.1:8081 `
  --output tmp/fabric-warehouse/<run-id>/read-six.json
```

Use only the six inline-value probes already frozen: `TOP` plus bracket identifier, `TRY_CONVERT`, leap-day `EOMONTH`, `LEN` trailing spaces, `JSON_VALUE`, and `ISNULL`. Each query has specified expected rows and the runner compares both engines, ordered values, names, and the supported type mapping. Unmapped result types and unknown decimal shape must stay unqualified, never count as a pass. The existing runner uses a read-only workload; confirm that property before running against a shared endpoint.

Then select a bounded, deterministic subset from the versioned T-SQL corpus. For each case, create the same tiny explicitly typed input table in the disposable Warehouse and Kaveon fixture catalog; seed identical rows containing duplicates, `NULL`, Unicode, boundary dates, and negative/large integers. Include representative scalar, aggregate, join, window, decimal, JSON, and date cases, and a paired unsupported/syntax-error case. Freeze SQL, setup DDL, expected rows and order, and the inclusion rationale in a new fixture before execution. Do not claim all 201 corpus cases have runtime or distributed qualification from a subset.

For successful cases compare exact ordered rows, duplicate multiplicity, `NULL`s, column names, logical types, and decimal precision/scale. Capture Fabric nullability separately because the current Kaveon statement response has no corresponding field. For errors capture success/failure, stable error class, native code/SQLSTATE, and message separately. Require exact equality only for a documented stable field; do not normalize different failures into a false “exact error” pass. Any missing metadata, unsupported type map, or unrecognized error is `unqualified` and fails the gate.

## Gate 2: transactional workflow and semantic boundary

Fabric side: in the disposable Warehouse, create only run-scoped target and staging tables with explicit types and a primary/business key represented in the data. Exercise this workflow on a single connection:

1. Seed a known target state and record its ordered row hash.
2. Begin a transaction; load a small batch into staging; `MERGE` insert/update rows into target; read the target from a second connection before commit; then roll back. Verify both connections see the pre-run target state and staging writes are absent.
3. Repeat with commit. Verify the exact target rows, duplicate behavior, updated/inserted counts, and post-commit state hash from a new connection.
4. Run a competing-writer case from two independent connections synchronized by a barrier. Both read the same initial row, then attempt conflicting updates. Record each transaction’s commit/abort outcome and final row. Assert the declared isolation invariant (one coherent winner, no torn/lost combined state); capture Fabric’s actual conflict behavior rather than assuming its error is equal to Kaveon’s.
5. Run a deterministic statement-error case inside an explicit transaction. Record the server/client error and transaction state immediately afterward, then verify that Fabric aborted the transaction and no partial write remains. Keep explicit client rollback as a fallback only if the transaction is still active.

Kaveon side: run the closest supported product-record workflow using `/v1/transaction/sql` against a fresh isolated product store and unique IDs: bounded `BEGIN`, multi-row `INSERT ... OUTPUT`, staged invisibility, `ROLLBACK`, `COMMIT`, product point reads, concurrent revision-CAS writers, and coordinator restart/recovery. Use the existing local transaction recovery runner only as local Kaveon evidence. A live Kaveon receipt requires its own target endpoint and image provenance.

**Do not call these two runs SQL transaction parity.** Fabric uses ordinary Warehouse tables; Kaveon’s presently qualified transaction endpoint uses product-record families and a bounded SQL subset. Compare customer-relevant invariants (atomic visibility, no partial batch, deterministic winner/conflict, recovered final state) as a workflow comparison, while separately listing non-overlapping SQL operations. General Warehouse-table `INSERT`/`MERGE`, staging tables, temp tables, procedures, and client-tool interoperability remain unsupported/unqualified on Kaveon until an equivalent target and client path are implemented and tested.

## Gate 3: latency, throughput, and cost

- Separate setup, statement execution, commit, verification reads, client result fetch, and cleanup. Use monotonic client wall timing and include server statement IDs/timings where available. Report both end-to-end transaction latency and per-step latency; never compare a client round trip on one system with server execution-only timing on the other.
- Execute one untimed warm-up, then at least 20 measured single-client batches per case; alternate which system runs first. For throughput, use an identical fixed batch and concurrency levels 1 and 4 with synchronized start, fixed duration or fixed operation count, no automatic retries, and count only committed, state-verified operations. Report successful transactions/second, conflicts, errors, timeouts, and p50/p95 latency. Keep the conflict test separate from uncontended throughput.
- Record Kaveon CPU/memory limits, coordinator/worker counts and SKUs, worker placement, storage mode, transaction-store configuration, and image digest. Record Fabric capacity SKU/region and the capacity metrics for the isolated test window. Report CU/capacity consumption only when measured and attribution is defensible. Report monetary cost only with the subscription’s applicable rate, currency, and pricing date; otherwise mark cost `not calculated` rather than inventing a per-query price.
- Repeat a clean run after cleanup, verify scratch state is empty, and retain both receipts. A one-time run establishes a workflow observation, not stable p95 or a general cost/performance claim.

## Receipt and pass criteria

One JSON receipt per run should include: schema version; UTC start/end; run ID; declared scope; source commit and dirty-tree state; Kaveon image digest and deployment topology; Fabric Warehouse identity (credentials omitted), region/capacity and DBMS/ODBC/pyodbc versions; fixture and SQL hashes; session settings; each operation’s SQL/action label, outcome, rows or state hash, column metadata, error fields, timing and query/transaction IDs; resource/capacity observations; cleanup result; and explicit limitations.

Pass read parity only when every declared read case has exact expected ordered values and all required mapped schema fields. Pass transactional workflow invariants only when rollback leaves no changes, commit publishes the whole batch, competing writers leave one coherent state, and restart/recovery behavior matches the declared Kaveon contract. Publish read parity, workflow-invariant comparison, general SQL transaction parity, performance, and cost as separate verdicts. Unknown or absent evidence remains open; it is not a pass.

## Current runnable commands and remaining harness work

Read-only live baseline:

```powershell
python docs/qualification/fabric-warehouse-2026-11-26/compare_live.py --help
python docs/qualification/fabric-warehouse-2026-11-26/test_compare_live.py
```

The first command only prints usage; the second validates comparator logic without a live Warehouse. The existing local Kaveon restart runner is `docs/qualification/fabric-warehouse-2026-11-26/local_transaction_recovery.py`; inspect its `--help` before invoking it and use an image built from the candidate revision. It does not connect to Fabric.

The first Fabric write workflow is implemented in `engine/qualification/fabric_transaction_workflow.py`. Its required `--allow-disposable-warehouse-writes` switch is an explicit write gate. Before connecting, it requires the ODBC `Server` attribute and expected server to match a `*.datawarehouse.fabric.microsoft.com` hostname; after connecting, it checks `DB_NAME()` against the expected database. It creates only a random `kaveon_q_<run-id>` schema, drops only the exact tables/schema it created, and writes a sanitized receipt that never includes the connection string or raw error text.

The current runner checks transaction-local visibility, a second connection's pre-commit snapshot, rollback and commit state hashes, two barrier-synchronized writers on the same row, and a statement-error rollback. Run it only against an approved disposable Warehouse:

```powershell
$env:KAVEON_FABRIC_ODBC_CONNECTION = '<connection string supplied through approved local secret handling>'
python engine/qualification/fabric_transaction_workflow.py `
  --expected-server '<workspace>.datawarehouse.fabric.microsoft.com' `
  --expected-database '<disposable-warehouse-name>' `
  --region '<Fabric capacity region>' `
  --capacity '<Fabric capacity SKU>' `
  --allow-disposable-warehouse-writes `
  --output tmp/fabric-warehouse/<run-id>/transactions.json
```

The Fabric credential is not configured in the current workspace, so only fail-closed behavior and unit tests have run; there is no live Fabric receipt or transaction verdict. Tests: `python -m unittest test_fabric_transaction_workflow.py` from `engine/qualification` (9 passed locally). The receipt records source commit/dirty state and runner hash, declared Fabric region/capacity, ODBC driver/DBMS and `pyodbc` versions, Warehouse identity, transaction/session IDs, state hashes, and cleanup outcome; secrets and raw error text are excluded. Cleanup failure forces the receipt to fail. The Kaveon HTTP comparison adapter, same-invariant paired receipt, restart/recovery comparison, 20-run latency/throughput gate, and Fabric capacity/cost attribution remain open. Do not infer Kaveon/Fabric transaction parity from this Fabric-only runner.

The statement-error probe checks `XACT_STATE()` and `@@TRANCOUNT` immediately after the induced failure, verifies transaction cleanup, and confirms the write is absent from a second connection. It passes only when Fabric automatically aborts the transaction as documented; if the transaction remains active, the runner rolls back to avoid leaving state behind but records the semantic check as failed.

Fabric Warehouse documents ACID transactions, snapshot isolation, and table-level DML locking. The harness records the actual competing-writer outcome rather than assuming a specific error string: [Transactions in Fabric Data Warehouse](https://learn.microsoft.com/en-us/fabric/data-warehouse/transactions). Its observation is still limited to the exact Warehouse, region, capacity, driver, and run recorded in the receipt.

### Pair the workflow receipts

`engine/qualification/fabric_transaction_pair.py` compares only shared workflow invariants from a passed live Fabric receipt and a passed Kaveon product-record receipt:

```powershell
python engine/qualification/fabric_transaction_pair.py `
  --fabric tmp/fabric-warehouse/<run-id>/transactions.json `
  --kaveon docs/qualification/fabric-warehouse-2026-11-26/local-transaction-workflow.json `
  --output tmp/fabric-warehouse/<run-id>/paired-workflow.json
```

The gate checks rollback visibility, atomic commit visibility, one-winner concurrent updates, and cleanup. It rejects mock Fabric receipts and incomplete or failed runs. A passing result is explicitly a workflow-invariant observation; it does not establish general SQL transaction parity, equivalent isolation levels, performance, or cost. Until a live Fabric receipt exists, no paired verdict can pass.
