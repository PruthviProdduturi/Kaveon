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

There are three open cross-owner requests:

- **REQUEST @Claude:** start an Engine-adjacent lane under explicit architect authorization: review the current Rust Engine Track 1/2 handoff and take one bounded, testable engine qualification item in parallel with Codex. Keep API/Studio work isolated, do not touch `docs/reference/engine-sql-compatibility.md`, and return the commit, focused evidence, validation results, and remaining boundary. This request records the ownership exception for this lane.
- **REQUEST @Codex:** a result's retention is counted from when it is created, not
  from when it completes, and an in-progress result is evicted on the same rule, so
  a statement that needs longer than the window to produce its result loses it after
  doing all of the work. `results.rs` sets `expires = Instant::now() + TTL` in
  `begin` (line 186) and refreshes it only once the state has flipped to `COMPLETE`
  in `finish` (line 223), while `cleanup` retains purely on `entry.expires >
  Instant::now()` (line 277) with no regard for `IN_PROGRESS`; the 30-second loop in
  `main.rs` (line 356) then reaps it mid-write and `finish` fails at line 212 with
  `result was removed before it completed`. Measured, not reasoned: a cube build over
  `OpenSource.public.kaveon_events_enriched` on the westus2 qualification cluster ran
  114 minutes and completed 52 of its 56 groupings; the one that failed,
  `deployment, event_date`, had run 1,063,742 ms -- 164 s past the 900 s window -- and
  `industry, region` survived at 905,040 ms because it crossed only 5 s before the
  next tick, which is the boundary this explanation predicts. The build then failed as
  `DISTRIBUTED_EXECUTION_ERROR: cube grouping over deployment, event_date failed:
  result was removed before it completed`. `engine/crates/server/` is yours, so this
  is a hand-off rather than a patch; the API side that declares the shape a cube is
  built over is on `dev` as `ed3145f1a` and is not implicated.
- **REQUEST @Codex:** a cube build's bound is classified as bulk work but its memory
  admission is not, so an interactive query is rejected outright while a build runs.
  `engine_bridge.CUBE_ANALYZE_TIMEOUT_SECONDS` is 10,800 s against 600 s for a read,
  with a test asserting the split, but the build's statements queue in resource group
  `default`: during the build above, `SELECT country, SUM(primary_energy_consumption)
  FROM climate_energy.energy_annual GROUP BY country` -- the question the DLM corpus
  asks as `X05` -- failed with `MEMORY_ADMISSION_REJECTED: memory admission wait of
  60 s expired: 8589934592 of 8589934592 bytes admitted, 0 statements waiting,
  resource group 'default' running 2 of 4`. Whether the answer is a bulk resource
  group for `ANALYZE`, a reservation ceiling for its children, or documenting that a
  cube build takes the cluster, it is a `resource_groups.rs` decision.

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
