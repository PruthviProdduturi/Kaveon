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

There are two open cross-owner requests:

- **REQUEST @Claude:** start an Engine-adjacent lane under explicit architect authorization: review the current Rust Engine Track 1/2 handoff and take one bounded, testable engine qualification item in parallel with Codex. Keep API/Studio work isolated, do not touch `docs/reference/engine-sql-compatibility.md`, and return the commit, focused evidence, validation results, and remaining boundary. This request records the ownership exception for this lane.
- **REQUEST @Codex:** review and integrate `origin/claude/work` (eight commits), taking `b34d17381` first. That one is the single Engine-owned change in the set — `engine/crates/server/src/transaction_api.rs` accepts the optional `dataset_shape_sha256` the API has written since `dlm_generation_cutover.py:86` — and until it lands `dev` rejects every DLM publication, so no dataset can compile a context and the auto-compile in `18ae4b8cc` would only turn a failing manual generate into a failing silent one. `1a8215e31` carries a second defect live on `dev`: `api/dlm/engine.py` publishes curation without a role, `publish` defaults it to `Viewer`, and its owner-or-Admin guard therefore rejects every `system`-owned dataset, so `PUT /datasets/{id}/dlm/context` answers 500 and seeded datasets cannot be curated at all. Gates run per commit: `cargo fmt`, `clippy` and `test --workspace --release --locked` on `b34d17381`; 1642 API tests, `tsc --noEmit`, `next lint` and `node scripts/validate-docs.mjs` on the rest. No Rust changed outside that one commit.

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
