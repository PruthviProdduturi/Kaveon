# Distributed runtime

The coordinator plans statements into validated stage DAGs and assigns versioned fragments to workers. Workers
scan pinned inputs, run vectorized Arrow operators, and exchange bounded partitions. The capability boundaries
below distinguish implemented behavior from deployment and production qualification.

## Execution shapes

| Shape | Runtime behavior | Evidence boundary |
|---|---|---|
| Scan, filter, project | Deterministic file and row-group partitions; projection and conservative predicate pruning where metadata permits. | Local and multi-worker correctness cases. Provider identity, object visibility, and throughput require deployment-specific qualification. |
| Grouped and global aggregates | Workers build partial aggregate states; final stages merge supported states. Partitioned paths can spill within configured limits. | Local and multi-worker correctness cases. Skew, disk exhaustion, and prolonged pressure remain open qualification areas. |
| Exact distinct | Supported distinct keys are repartitioned so equal values meet at the same worker before final aggregation. | Focused local and multi-worker cases; scale and skew limits are not implied. |
| Joins | Supported equality joins use hash repartition or bounded broadcast plans. Semi/anti, outer, and residual forms follow narrower planner rules. | Representative multi-worker cases exist. High-skew, high-cardinality, and sustained-load behavior needs broader qualification. |
| Sort and TopN | Partial and final operators reduce data before global ordering; bounded external runs are available when spill is configured. | Operator and distributed correctness cases. Cloud disk-pressure behavior remains unqualified. |
| Windows and set operations | Supported partitioned windows and set-operation shapes are distributed when the planner can preserve their semantics. | Feature-specific local and multi-worker coverage; not every mixed-key or fully parallel shape is covered. |

## Stage and exchange model

The coordinator resolves a catalog snapshot, pins storage versions where supported, and builds a validated stage graph.
Workers execute immutable fragments. Exchanges partition Arrow batches by join or grouping keys, or use broadcast
and round-robin delivery for supported plans. A bounded broadcast is selected only when the build side fits its
configured memory contract.

Arrow IPC exchange envelopes identify the query, stage, attempt, and partition. Stores enforce configured byte and
count limits and idempotent writes; retries use a new attempt identity so stale output is not consumed. Producer
outputs stream in bounded chunks. The receiver writes incoming bytes to a replayable spool. Once the Arrow schema arrives, it can decode batches while the download continues. A retry can read the same spool from the beginning.

### Reading exchange metrics

For each completed fragment task, `exchange_input_bytes` counts encoded Arrow IPC bytes received by task completion. Replaying the same local payload adds no network bytes. `exchange_output_bytes` counts uploaded payload bytes. Both exclude HTTP headers. Neither measures decoded memory usage.

For a fully consumed exchange with one fetch per output, compare the producer and consumer totals across all tasks. Early termination, retries, repeated fetches and incomplete task history can make those totals differ. Check the plan and task attempts before treating a mismatch as data loss.

Set `KAVEON_EXCHANGE_COMPRESSION=lz4` on all nodes to try LZ4 framing. Compare identical snapshots and plans with compression off and on. Check result equality, CPU time, exchange bytes and latency before enabling it for a workload.

The Helm chart's current defaults enable the coordinator exchange spool and disable worker exchange spooling.
Effective values can override these defaults. Compose and other deployment profiles may differ; inspect the
rendered configuration for the deployment being qualified.

## Retry, cancellation, and cleanup

Task retries and bounded stage re-execution can recover supported worker-loss cases while at least one eligible
worker remains. Cancellation propagates to active tasks, and terminal query cleanup releases its exchange and
lifecycle state. These mechanisms do not recover a coordinator failure or guarantee that rows already delivered
to a client can be replayed without duplication.

Local Docker checks cover worker-loss retry and cancellation cleanup. Candidate cloud qualification covers a limited distributed query and an ADLS read. These checks do not establish recovery from cloud node or disk failure, rolling upgrades, sustained mixed workloads, or multi-coordinator failure. See the [qualification summary](qualification-evidence.md) for tested scope and limits.

## Memory and admission

Statements and tasks pass through bounded admission queues. Query and operator reservations fail closed against
configured budgets. Supported aggregates, joins, sorting, and TopN can spill when a spill root is configured.
Spill and exchange limits are per node and per query as documented in the [settings reference](settings.md).

Worst-case skew, disk exhaustion, hard process-RSS guarantees, and sustained shared-load behavior require broader
qualification. A passing operator test alone does not establish those properties.

## Remaining work

- Extend the existing runtime-filter path and cost-based planning across more query shapes.
- Qualify end-to-end backpressure with slow consumers and sustained multi-worker traffic.
- Qualify aggregate and join spill under skew, disk exhaustion, and sustained multi-worker pressure; the mechanisms exist, but these operating conditions are not yet qualified.
- Qualify storage identity, node and disk faults, upgrades, backup/restore, and rollback in each target cloud.
- Design durable metadata consistency and recovery before supporting multiple active coordinators.
