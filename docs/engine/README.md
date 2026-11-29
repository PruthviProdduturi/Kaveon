# Kaveon Engine

Kaveon Engine is Kaveon's distributed SQL runtime: a Rust coordinator plans
queries and schedules work to Arrow-based workers, which read registered lake
data in place. Its boundaries are explicit: the Engine catalog is
coordinator-local metadata, KaveonDB owns Studio product records, and neither
design implies shared multi-coordinator state.

The product documentation lives in one **Engine** section in Studio Docs. The
pages describe the product; the Markdown references here provide deeper
operator, developer, and qualification detail. Keep both aligned with the
implementation and its tests.

## Engine section

| Reader's question | Product page | Repository reference |
|---|---|---|
| What is Engine and where does it fit? | [Engine overview](https://kaveon.io/docs/engine) | This page |
| How does a query move through the system? | [Architecture](https://kaveon.io/docs/engine/architecture) | [Architecture and startup](architecture-and-startup.md) |
| Which features and limits are available? | [Engine features](https://kaveon.io/docs/engine/capabilities) | [Operations and roadmap](operations-and-roadmap.md) |
| Which SQL forms and result types work? | [SQL and execution](https://kaveon.io/docs/engine/sql) · [SQL compatibility](https://kaveon.io/docs/sql-compatibility) | [SQL reference](../reference/engine-sql-compatibility.md) |
| How does the optimizer reduce work? | [Query optimization](https://kaveon.io/docs/engine/optimizer) · [Statistics and precomputed answers](https://kaveon.io/docs/engine/statistics) | [Statistics and precomputed answers](statistics-and-precomputed-answers.md) |
| How do stages, exchange, retry, and cancellation work? | [Distributed runtime](https://kaveon.io/docs/engine/distributed) | [Distributed runtime](distributed-runtime.md) |
| Which storage and catalog paths are supported? | [Storage and catalogs](https://kaveon.io/docs/engine/storage) | [Storage and catalogs](storage-and-catalogs.md) · [Connector matrix](../reference/connector-capabilities.md) |
| How are memory and admission bounded? | [Memory management](https://kaveon.io/docs/memory) | [Memory reference](../reference/engine-memory-management.md) |
| Which settings can operators change? | [Configuration](https://kaveon.io/docs/engine/configuration) | [Settings reference](settings.md) |
| What is actually qualified? | [Qualification](https://kaveon.io/docs/engine/qualification) | [Qualification boundaries](qualification-evidence.md) |
| How do clients connect and administer the Engine? | [Kaveon CLI](https://kaveon.io/docs/cli) · [API reference](https://kaveon.io/docs/api-reference) | [CLI guide](../guides/engine-cli.md) · [HTTP API](../reference/api.md) |
| How are catalog access and audit controlled? | [Authentication and access](https://kaveon.io/docs/auth) | [Engine governance](governance.md) |

Installation, deployment, upgrades, and service operation are shared under
[Deploy & Operate](https://kaveon.io/docs/installation); the Engine section
links to those pages rather than maintaining a competing deployment guide.

## Evidence and claim boundaries

“Available” means implemented within the boundary stated by the feature page.
It does not mean every query, provider, cluster size, or failure mode is
production-qualified. A performance or reliability statement must identify
the build, query or corpus, source snapshot, cache conditions, resource limits,
topology, repetitions, and exact-result/schema outcome that support it.

Local Docker evidence is local evidence. It must not be presented as cloud or
production qualification. A candidate built from a dirty tree does not qualify
a clean published release. Per-run reports, logs, credentials, account or
tenant identifiers, and workstation-specific paths stay in the maintainer
evidence store; publish only sanitized summaries that help a reader judge
whether a result applies to their workload.

Update the product page and its detailed feature reference together when a
behavior boundary changes. Do not maintain duplicate feature inventories or
turn session progress into documentation. The compatibility reference must
state SQL form, type, NULL/error behavior, client-visible result schema, and
local/distributed scope. Unsupported combinations should fail clearly rather
than be implied by parser acceptance.
