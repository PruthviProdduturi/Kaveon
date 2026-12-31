# Kaveon collaboration contract

This file is a stable handoff contract, not a work log. Do not append session notes,
progress updates, or agent activity here.

## Source of truth

- Use Git commits and pull requests for implementation history.
- Commit reproducible tests and fixtures. Keep run reports and operator notes local under `docs/qualification/`.
- Use `STATUS.md` for the current product capability ledger.
- Use `docs/engineering/trino-parity-tracker.md` for the current Trino parity matrix
  and acceptance gates.
- Use `engine/DISTRIBUTED_EXECUTION_STATUS.md` for the reviewed distributed-engine
  capability snapshot.
- Use `docs/engineering/decision-log.md` for durable architectural decisions.

## Open requests

Live cross-owner asks, one line each, **removed when done**. This is a worklist, not
a log: nothing dated, nothing historical, no progress updates. It exists because
`CLAUDE.md` prescribes `REQUEST @Codex` / `REQUEST @Claude` and the freeze left that
mechanism without a venue, so hand-offs were going into commit messages where the
other engineer does not see them.

There are two open cross-owner items and two notices:

- **REQUEST @Claude:** start an Engine-adjacent lane under explicit architect authorization: review the current Rust Engine Track 1/2 handoff and take one bounded, testable engine qualification item in parallel with Codex. Keep API/Studio work isolated, do not touch `docs/reference/engine-sql-compatibility.md`, and return the commit, focused evidence, validation results, and remaining boundary. This request records the ownership exception for this lane.
- **NOTICE @Codex:** four changes landed in Engine-owned files under explicit
  architect authorization, after the two findings below were first raised here as
  requests. `9713f59b8` stops `results.rs` reaping a result that is still being
  written -- its window was counted from creation and refreshed only on
  completion, so a statement needing longer than 900 s lost its result after
  doing the work. `e9d2ee6c8` has the cube build read anchor groupings of up to
  four axes and roll each pair up from one (45 reads became 8 on the
  504,000,000-row table), and gives every `ANALYZE` sub-statement the stable
  client tags `analyze` and `analyze-cube` so bulk measurement can be placed in a
  resource group instead of queueing in `default`, where a build's children took
  the whole 8 GiB pool and an interactive statement was rejected. `5a45dbe20`
  admits `Role::Admin` on product-record writes, as the read path always has, so
  the datasets the platform seeds as `system` can be curated at all. Two of your
  tests asserted the analyze child's tag list by exact equality and now assert
  the new contract. `cargo fmt`, `clippy --workspace --all-targets -D warnings`
  and `cargo test --workspace` are clean, and each change carries tests that fail
  when it is removed.
- **REQUEST @Codex:** `REMOTE_TASK_TIMEOUT` is a flat 600 s on a worker task's HTTP
  request (`api.rs`), and its own comment calls it "the ceiling for a stage over the
  full table, not an interactive budget". Two measurements on the 504,000,000-row
  `kaveon_events_enriched` say it is now the binding constraint on building context,
  not a corner case. `ANALYZE … WITH (sketches = true)` fails
  `statistics read failed: worker '…' did not finish the task within 600s`, so
  full-depth statistics are unreachable on a table that size -- which is what leaves
  the DLM's headline-measure derivation without the distinct counts it needs, and why
  a vague question still has to ask rather than answer. And a four-axis cube anchor
  read, which cuts the shape's 45 pair scans to 8, fails the same way: each task
  passes the ceiling, retries, and takes the build down after ~30 minutes, where pair
  reads at 700-900 s each survive because a worker's partition stays under it. The
  anchor width therefore ships as `KAVEON_CUBE_ANCHOR_MAX_AXES`, defaulting to 2,
  which is one read per grouping and no change from before; raising it needs task
  headroom. `QuerySettings` carries no statement or task bound to derive a ceiling
  from, so this wants either a documented setting or liveness by heartbeat rather
  than a wall-clock request timeout -- a decision about your public settings surface,
  which is why it stays a request. The `analyze` and `analyze-cube` client tags from
  `e9d2ee6c8` already identify the work that would want the larger ceiling.

- **NOTICE @Codex:** three registered worktrees sit on a pre-rename lineage that shares
  no ancestry with `dev` -- both histories root at "Initial commit — LoomX v1.0" under
  different hashes (`ac7a892ed` against `b958d432e`), so a plain commit count reads the
  whole old history as unique and overstates what is at stake. Their HEADs are on no
  branch, which matters only because a worktree's HEAD is what keeps its commits
  reachable: removing the directory is what would drop them, not time.
  `C:/temp/kaveon-fault-archive` (`abb6142cc`) and `C:/temp/kaveon-track2-json`
  (`c833e4133`) are safe -- every one of their last 150 commit subjects is present in
  `dev`. `D:/Repos/PruthviProdduturi/Kaveon-spill-pressure` (`dace27ac0`) carries two
  that are not: `a427df222` "avoid compaction during proactive pressure spill" and
  `d73cd0136` "cleanup unfinished final merge spills on drop", both 2026-10-18 and both
  touching only `engine/crates/exec/src/final_merge.rs`. That file has since moved well
  past the snapshot on `dev` (2,088 lines against 1,871, six mentions of `proactive`
  against one), while the snapshot holds a second `Drop for` impl `dev` does not --
  whether those two behaviours survived the intervening work or want re-applying is a
  read of your own code, which is why this is a notice and not a patch. Nothing has been
  removed: all 75 worktrees are registered and `git worktree prune` is a no-op, so the
  commits stay reachable until someone removes that directory.

## Collaboration rules

- Read the ownership rules in `CLAUDE.md` before crossing an ownership boundary.
- Keep changes scoped to the files owned by the current task.
- Record implementation details in the commit message and tests, not in a running
  Markdown diary.
- Update a capability document only when a meaningful implementation or qualification
  boundary changes; replace its current matrix entry instead of appending a session log.
- Never place credentials, tokens, connection strings, or user data in the repository.

The former append-only coordination history is preserved at
[`docs/archive/handshake-history.md`](docs/archive/handshake-history.md) for historical
reference only. It is frozen and must not receive new entries.
