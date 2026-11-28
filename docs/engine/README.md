# Kaveon Engine

Kaveon Engine is a Rust SQL engine with vectorized Arrow execution, a coordinator/worker runtime, and native readers for supported lake formats. This documentation describes supported behavior, explicit limits, and the qualification boundary for each claim.

## Availability and evidence

The Engine is available for local Docker and self-hosted use within the documented feature boundaries. Public qualification summaries describe the tested workload and its limits; detailed run records and deployment identifiers stay in private maintainer records. A candidate result does not qualify a clean release or production-wide behavior.

Use these evidence labels consistently:

| Evidence label | What it establishes |
|---|---|
| Unit/operator | A local implementation path and focused semantics pass. |
| End-to-end local | The coordinator path runs against the local fixture and returns the expected result. |
| Multi-worker Docker | Coordinator/worker execution passes on the recorded image, worker count, and query shapes. |
| Cloud deployment | The exact image and identity/storage configuration pass on the named cloud environment. This does not imply sustained production qualification. |
| Production qualification | Scale, concurrency, recovery, security, backup/restore, upgrades, and rollback meet explicit release gates. |

The November 28 candidate has bounded SQL, distributed execution, and ADLS read evidence. Current local-source checks cover SQL semantics, client result behavior, workspace tests, formatting, and Clippy. These results do not replace a clean published release qualification, and they do not close identity rotation, node/disk failure, sustained mixed-workload, multi-coordinator, backup, restore, upgrade, or rollback gates. See the [qualification summary](qualification-evidence.md) for the public scope and limitations.

## Documentation map

- [Architecture and startup](architecture-and-startup.md)
- [SQL and execution](sql-and-execution.md)
- [Distributed runtime](distributed-runtime.md)
- [Storage and catalogs](storage-and-catalogs.md)
- [The learning engine](learning-engine.md)
- [Memory management](../reference/engine-memory-management.md)
- [Settings reference](settings.md)
- [HTTP API](../reference/api.md)
- [SQL compatibility](../reference/engine-sql-compatibility.md)
- [Operations and roadmap](operations-and-roadmap.md)

## Manual structure and ownership

The product documentation has one Engine section: `/docs/engine` is its landing
page, and the linked routes below are chapters in that manual. The Markdown
files in this directory are the repository references for the same topics;
they are not a second Engine product or a separate “Engine Manual” section.
Keep chapter names, scope, and support boundaries aligned between the web pages
and these references. Do not copy the full SQL or configuration inventories
into the landing page.

| Manual area | Route or source of truth | Required coverage | State |
|---|---|---|---|
| Overview | `/docs/engine` | Engine boundary, architecture at a glance, maturity, runnable start, and links to every chapter. | Exists; keep concise. |
| Capabilities | `/docs/engine/capabilities` | Implemented scope, exact limits, what has been tested, and clearly separated future work. | Exists; reconcile with the SQL/storage/operations references. |
| Installation and deployment | `/docs/installation`, `/docs/deployment` | Docker, Linux VM, Helm/AKS, identity and storage setup, networking, upgrade, and deployment-specific prerequisites. | Shared Deploy & Operate docs; link here rather than duplicate. |
| Clients and protocol | `/docs/api-reference`, `/docs/cli` | Native CLI setup, HTTP statement lifecycle, authentication, pagination/results, cancellation, errors, and client-visible SQL types. | References exist; add an Engine-focused client entry page only if the shared references do not answer these questions end to end. |
| Security and access | `docs/engine/governance.md`, `/docs/auth` | Principals, roles, catalog visibility, service credentials, TLS, storage identity, and security boundaries. | Markdown reference exists; public Engine-specific route/summary is a documented gap. |
| Architecture | `/docs/engine/architecture` | Coordinator and worker roles, query lifecycle, metadata ownership, and service boundaries. | Exists. |
| SQL language | `/docs/engine/sql`, `docs/reference/engine-sql-compatibility.md` | Statement forms, types/coercions, NULL and error behavior, client-visible result types, and explicit unsupported forms. | Exists but compatibility matrix is dense; split by SQL area only after the full inventory is audited. |
| Functions and operators | SQL compatibility reference, grouped by function family | Aggregate, array/map/row, string/regex, date/time, JSON, math, window, and comparison semantics with examples and edge cases. | Inventory exists in one long reference; publish navigable family sections/pages after code-to-test audit. |
| Query optimization | `/docs/engine/optimizer` | Rewrite rules, statistics, pruning, join selection, plan inspection, estimates versus measurements, and limits. | Exists. |
| Distributed runtime | `/docs/engine/distributed` | Stages, fragments, exchanges, scheduling, retries, cancellation, worker loss, and failure boundaries. | Exists; distinguish implemented recovery from unqualified recovery. |
| Storage and catalogs | `/docs/engine/storage`, `docs/reference/connector-capabilities.md` | Format/provider matrix, snapshot semantics, catalog metadata, object identity, credentials, read/write scope, and unsupported table features. | Exists across references; reconcile one capability matrix and link it from both. |
| Memory and resource management | `/docs/memory`, `docs/reference/engine-memory-management.md` | Admission, reservations, concurrency, spill, exchange limits, and per-node accounting. | Exists; keep the detailed settings out of the overview. |
| Administration and observability | `/docs/operations`, `/docs/api-reference`, `docs/engine/operations-and-roadmap.md` | Health/readiness, metrics, query/task inspection, logs, cancellation, restart, backup/restore, upgrade and rollback procedures. | Shared docs exist; add an Engine-specific operating path and clearly label unqualified procedures. |
| Configuration reference | `/docs/engine/configuration`, `docs/engine/settings.md` | Defaults, units, precedence, role, mutability, Helm mapping, and safe operational consequences for every setting. | Exists; validate against source and rendered charts before marking verified. |
| Qualification and performance | `/docs/engine/qualification`, `docs/engine/qualification-evidence.md` | Evidence levels, pinned builds, corpus and topology, exact-result checks, benchmark protocol, current measured scope, and open gates. | Exists; public summary only, raw records stay in the local/release evidence store. |
| Developer guide | Existing repository contribution and qualification instructions | Build/test workflow, crate boundaries, adding SQL behavior, differential tests, and how maintainers qualify changes. | Maintainer material; do not imply a public plugin/extension API unless one is supported. |
| Terminology and releases | Terminology defined in each chapter; `/docs/releases` | Stable terms, version policy, release notes, and behavior changes. | Release page exists; a standalone glossary does not. Add one only if repeated terms cannot be explained clearly in their owning chapters. |

This matches the useful shape of a mature engine manual—overview, install,
clients, security, administration, optimizer, storage/connectors, SQL and
function references, developer guidance, and release information—without
copying another engine's pages or promising capabilities Kaveon does not have.
In particular, a connector catalog must describe Kaveon's actual storage paths;
it must not suggest a general federated connector framework when that is not
implemented.

### SQL compatibility chapter contract

The SQL chapter must not imply broad compatibility from parser support or a
single successful query. For every published compatibility claim, state the
relevant SQL form, types, null/error behavior, client-visible schema/result
types, and whether the shape is local, distributed, or both. Keep the exhaustive
function/operator matrix in the SQL compatibility reference. The Engine manual
should summarize how to find and interpret that matrix rather than maintain a
second list.

The Trino comparison is a qualification lens, not the product's identity. Use
neutral wording in the manual: describe Kaveon's own behavior and limitations;
mention a Trino version only in a reproducible comparison report or a narrowly
scoped compatibility note. Never claim that Kaveon is a general Trino
replacement based on a finite corpus.

### Public evidence policy

Public readers need evidence summaries and reproducible scope, not the complete
maintainer evidence directory. Publish only what helps a user decide whether a
claim applies to their workload:

- tested release or immutable image identity and date;
- corpus or workload name and version, input snapshot, and relevant topology;
- exact-result and schema outcome, plus the measured metric and comparison
  conditions when a performance claim is made;
- limitations, known exclusions, and the next qualification gate.

Keep per-run JSON, detailed logs, internal endpoints, account/subscription and
tenant identifiers, storage paths, credential names, and workstation-specific
commands in the local qualification record. Public reports may link to a
sanitized harness or fixture when it is safe and useful, but should not expose
deployment secrets or imply that local Docker evidence is cloud or production
qualification. A public summary must point to a retained internal report by a
non-sensitive report ID or release reference, not by a local filesystem path.

For the current work, local SQL and client passes identify the tested binary
but do not fully attest its source tree; the 504M-row performance report records
a dirty worktree and shows Kaveon slower than the matched local Trino run. These
are not release claims. Publish a scoped result only after the report is tied
to a clean, identified build and the matched comparison is repeated under the
documented conditions.

### Documentation-first completion order

Before broad implementation work resumes, complete these editorial gates in
order:

1. Finalize the Engine manual's chapter map and define one owner/source for each
   topic, as listed above.
2. Audit the SQL compatibility reference against parser, binder, physical
   operators, result serialization, and differential tests. Mark each entry as
   supported, bounded, unsupported, or not yet qualified; do not use “full
   support” without a complete combination matrix.
3. Write the Trino comparison protocol: pinned versions, client/protocol,
   fixtures and snapshot hashes, exact schema/value/error comparison,
   cold/warm cache rules, resource matching, repetitions, and pass thresholds.
4. Publish the current gap list and qualification status from verified evidence
   only. Keep raw run artifacts local and map each gap to its implementation
   and test work.
5. Only then take implementation items from the documented gap list, update
   their behavior and tests, and revise the manual after verification.

This order prevents documentation from turning planned behavior into a shipped
claim and prevents a comparison result from drifting away from the workload
that produced it.

Evidence should be attached to a specific image, source revision, test command, and environment. Historical reports stay labeled with their original date and digest; they are not silently upgraded to describe newer code. Keep durable qualification artifacts separate from session notes and activity logs.
