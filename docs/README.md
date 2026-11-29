# Kaveon Documentation

This index separates runtime documentation from design and research material. Use
the **Current**, **Alpha**, and **Target** labels consistently: current features run
in Studio/API, alpha features are implemented but incomplete, and target features
are planned rather than executable.

## Start here

- [Project overview](../README.md)
- [Current release status](../STATUS.md)
- [Architecture and maturity boundaries](../ARCHITECTURE.md)
- [Deployment](../DEPLOYMENT.md)
- [Security model and open gaps](../SECURITY.md)
- [Contributing](../CONTRIBUTING.md)

## Runtime guides

- [Engine technical manual](engine/README.md)
- [Engineer 2 continuation brief](engineering/codex-continuation.md)
- [Iceberg test fixture](../scripts/make-iceberg-fixture.py) — generate an Iceberg table and its Parquet comparison data
- [The 9/10 program](engineering/nine-of-ten-program.md) — the 2026-09-18 baseline scores per area, what 9 means, and the ordered workstreams
- [Decision log](engineering/decision-log.md) — the dated non-obvious calls with their reasons and consequences, each cited to a commit or HANDSHAKE row
- [Self-host Kaveon](guides/self-hosting.md) — one command on any Docker host; choosing the system store
- [System storage](engineering/system-storage.md) — the design for one configured store holding everything Kaveon knows about itself, and the part that is still the Engine's SQLite catalog
- [Run the full stack locally with Docker](guides/local-stack.md)
- [Use the Engine CLI](guides/engine-cli.md)
- [Deploy and connect to the Engine on AKS](engineering/azure-deployment-guide.md)
- [Build cached Engine images in ACR](engineering/engine-acr-build-cache.md)
- [Query troubleshooting](guides/query-troubleshooting.md)
- [CLI compatibility and remaining gaps](engineering/cli-compatibility.md)
- [Cut a CLI release (tag, winget, Homebrew)](engineering/cli-release.md)
- [Engine UI access and query attribution](engineering/engine-ui-access.md)
- [Connect data sources](guides/data-sources.md)
- [Use SQL Lab](guides/sql-lab.md)
- [Build charts](guides/charts.md)
- [Build dashboards](guides/dashboards.md)
- [Run the OpenSource product showcase](guides/product-showcase.md)
- [Natural-language query flow](guides/nl-to-sql.md)
- [Restore the hosted demo cluster](guides/demo-cluster-restart.md) — why it is offline, what a restart costs, and the shape decision to make first
- [Deploy Kaveon](../DEPLOYMENT.md) — local Docker, Linux VM and Azure Kubernetes Service

## References

- [HTTP API](reference/api.md)
- [Configuration](reference/configuration.md)
- [Engine SQL compatibility](reference/engine-sql-compatibility.md)
- [Engine memory management](reference/engine-memory-management.md)
- [Engine settings reference](engine/settings.md)
- [The learning engine: statistics, sketches, context answers and what the readers skip](engine/learning-engine.md)
- [Engine governance: resource groups and the audit ledger](engine/governance.md)
- [Connectors: Delta, Iceberg, Parquet, storage, and how to register them](reference/connector-capabilities.md)
- [Operations and troubleshooting](operations-troubleshooting.md)
- [Upgrade and version policy](upgrade-version-policy.md)
- [Release notes and changelog guidance](release-notes.md)
- [Engine execution pipeline](reference/kaveon-engine-pipeline.svg)
- [Platform architecture](reference/kaveon-platform-architecture.svg)
- [Deployment topology](reference/kaveon-deployment-topology.svg)
- [DLM flow](reference/kaveon-dlm-flow.svg)

The FastAPI service also exposes generated OpenAPI documentation at `/docs` while
it is running. The Engine HTTP API does not currently publish an OpenAPI document.

## Product and research documents

- [Product strategy](product-strategy.md) — roadmap and positioning; target claims
  are not runtime guarantees.
- [Data Language Model](whitepaper-dlm.md)
- [DLM curation](whitepaper-dlm-curation.md)
- [Adaptive context routing](whitepaper-adaptive-context-routing.md)
- [Template-based NL-to-SQL](whitepaper-nl-to-sql.md)
- [Adaptive-context patent draft](patent-adaptive-context-routing.md)
- [Kaveon and Trino: architectural comparison](research/kaveon-vs-trino.md)
- [Kaveon Engine and Fabric SQL analytics endpoint](research/kaveon-engine-vs-fabric-sql-analytics-endpoint.md)
- [Kaveon and unified transactional/analytical platforms](research/kaveon-vs-htap-platforms.md)

White papers and the patent draft contain research descriptions and historical
measurements. They are not substitutes for current capability status. Performance
numbers require their original dataset, hardware, cache state, version, and date
before they can be treated as reproducible benchmarks.

The former KaveonDB scorecard is a historical assessment and is not linked as a
current product position. Use the live [Engine qualification status](/docs/engine/qualification)
and [Kaveon vs Trino comparison](/docs/research/trino) for current scope.

## Archive

[`archive/`](archive/README.md) holds prior designs and execution plans
(Studio and CLI, August–September 2026). They describe superseded structure
or work since done and are not current product documentation.
