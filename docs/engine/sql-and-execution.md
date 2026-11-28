# SQL and execution

Kaveon Engine accepts a deliberately bounded SQL surface. A statement is supported only when parsing, binding,
planning, physical execution, and result semantics all work for the documented type and query shape. Parser
acceptance alone is not a support claim.

## Supported SQL

The maintained [SQL compatibility reference](../reference/engine-sql-compatibility.md) is the source of truth for
functions, types, NULL behavior, supported query forms, and explicit rejections. It covers read queries,
aggregates, joins, subqueries, CTEs, windows, set operations, arrays, maps, JSON, date/time, and catalog metadata.
Each entry is bounded; a listed feature does not imply every combination or execution path is qualified.

General table-changing SQL (`INSERT`, `UPDATE`, `DELETE`, and `MERGE`) over lake tables is outside this analytical surface.
Product-record writes use the separate KaveonDB transaction API. Catalog DDL changes Engine definitions and is
subject to the Engine catalog's authorization and revision rules.

## Planning and execution

The coordinator resolves the caller-visible catalog snapshot, binds identifiers and types, applies supported
logical rewrites, and constructs physical operators. When a query shape has a valid distributed plan, the
coordinator forms stages and dispatches immutable fragments to workers. Otherwise, it can use a supported
coordinator-local path or reject the query if no safe implementation exists. Query records expose the selected
path and execution detail.

The result cache is coordinator-local. It keys entries by normalized statement, catalog snapshot, pinned Delta
versions, and time zone; clients can bypass it per request. The cache is an optimization, not a product-state
authority. See [settings](settings.md#result-cache) and [storage and catalogs](storage-and-catalogs.md).

See the [query optimization guide](/docs/engine/optimizer) for the implemented pushdown and pruning rules,
statistics freshness, bounded join planning, and plan inspection commands. These rules are shape-dependent; the
guide records their preconditions and does not claim general adaptive optimization.

## Qualification boundary

Qualification applies to the exact source or image, query corpus, storage
configuration, and worker topology that were checked. Passing a focused
suite does not establish every SQL combination, cloud storage behavior,
production scale, or recovery property. See the [qualification summary](qualification-evidence.md)
for the public scope and the repository qualification guide for repeatable
procedures. Keep detailed reports and run-specific identifiers in maintainer
records.
