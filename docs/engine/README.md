# Kaveon Engine

Kaveon Engine is the distributed SQL query engine in Kaveon: a Rust coordinator plans supported analytical queries, Arrow workers execute fragments, and readers access registered lake data in place. KaveonDB owns Studio's transactional product records; the Engine has its own analytical catalog metadata.

## Query architecture

![Kaveon Engine architecture: clients submit SQL to a coordinator; workers execute distributed fragments over pinned lake snapshots, exchange Arrow partitions, and return measured results](../reference/kaveon-engine-architecture.svg)

A statement follows one coordinated path:

`Connect → resolve catalog and snapshot → parse and bind → optimize → build stages → admit and schedule → execute and exchange → collect result`

The coordinator owns session and catalog resolution, planning, admission, stage scheduling, cancellation, retry decisions, and root-result collection. Workers validate and execute assigned fragments, read their pinned table inputs, and report task state. When a plan requires repartitioning, workers exchange bounded Arrow IPC data. Table bytes do not pass through the coordinator.

The native Engine catalog currently uses coordinator-local SQLite/WAL. It is not shared high-availability metadata. KaveonDB is a separate transaction authority for datasets, charts, dashboards, saved queries, and other Studio product records; it is outside the analytical query data path.

## Engine section

Use the product pages for the Engine overview and focused feature guides. The repository references below hold implementation, operator, and qualification detail.

| Reader's question | Product page | Repository reference |
|---|---|---|
| What is Engine and where does it fit? | [Engine overview](https://kaveon.io/docs/engine) | This page |
| How does a query move through the system? | [Architecture](https://kaveon.io/docs/engine/architecture) | [Architecture and startup](architecture-and-startup.md) |
| Which features and limits are available? | [Engine features](https://kaveon.io/docs/engine/capabilities) | [Operations and roadmap](operations-and-roadmap.md) |
| Which SQL forms, types, and result semantics work? | [SQL and execution](https://kaveon.io/docs/engine/sql) · [SQL compatibility](https://kaveon.io/docs/engine/sql-compatibility) | [SQL compatibility reference](../reference/engine-sql-compatibility.md) |
| How does the optimizer reduce work? | [Query optimization](https://kaveon.io/docs/engine/optimizer) · [Statistics and precomputed answers](https://kaveon.io/docs/engine/statistics) | [Statistics and precomputed answers](statistics-and-precomputed-answers.md) |
| How do stages, exchange, retry, and cancellation work? | [Distributed runtime](https://kaveon.io/docs/engine/distributed) | [Distributed runtime](distributed-runtime.md) |
| Which storage and catalog paths are supported? | [Storage and catalogs](https://kaveon.io/docs/engine/storage) | [Storage and catalogs](storage-and-catalogs.md) · [Connector matrix](../reference/connector-capabilities.md) |
| How are memory and admission bounded? | [Memory management](https://kaveon.io/docs/engine/memory) | [Memory reference](../reference/engine-memory-management.md) |
| Which settings can operators change? | [Configuration](https://kaveon.io/docs/engine/configuration) | [Settings reference](settings.md) |
| What is qualified? | [Qualification](https://kaveon.io/docs/engine/qualification) | [Qualification boundaries](qualification-evidence.md) · [Sanitized 504M receipts](../engineering/evidence/engine-504m-local-receipts-2026-12-09.json) |
| How do clients connect and administer the Engine? | [Kaveon CLI](https://kaveon.io/docs/cli) · [API reference](https://kaveon.io/docs/api-reference) | [CLI guide](../guides/engine-cli.md) · [HTTP API](../reference/api.md) |
| How are catalog access and audit controlled? | [Authentication and access](https://kaveon.io/docs/auth) | [Engine governance](governance.md) |

Installation, deployment, upgrades, and service operation are shared under [Deploy & Operate](https://kaveon.io/docs/installation); the Engine section links to those pages rather than maintaining a competing deployment guide.

## Availability and evidence

“Available” means implemented within the boundary stated by the feature page. It does not mean every query, provider, cluster size, or failure mode is production-qualified. A performance or reliability statement must identify the build, query or corpus, source snapshot, cache conditions, resource limits, topology, repetitions, and exact-result/schema outcome that support it.

Local Docker evidence is local evidence. It is not cloud or production qualification. The 504M receipts in this repository describe an isolated candidate build and a bounded set of shapes; they do not establish general superiority for either engine. The active evidence ledger and outstanding work are in the [Engine competitive qualification handoff](../engineering/engine-competitive-qualification-handoff.md).

## Related product guides

- [Deploy Kaveon](https://kaveon.io/docs/installation) — installation and infrastructure.
- [Kaveon CLI](https://kaveon.io/docs/cli) — install, connect, query, and administer Engine catalogs.
- [Authentication and access](https://kaveon.io/docs/auth) — identities and access behavior.
- [Operations](https://kaveon.io/docs/operations) — health, maintenance, and deployment operations.
- [HTTP API](../reference/api.md) — platform and Engine endpoints.
