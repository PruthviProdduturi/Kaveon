# Connectors

Kaveon Engine reads registered lake tables in place through its native
catalogs. Supported readers cover Delta, Iceberg, and Parquet on local disk or
ADLS Gen2; S3 support is implemented but not qualified against a live bucket.
Separately, the platform API connects to supported external SQL systems for SQL
Lab, datasets, and the DLM. This page records implementation, qualification,
and registration boundaries for both paths.

"Implemented" means the code is in the shipping path. "Qualified" means it has
been run end to end on the test cluster against real data and recorded under
`docs/qualification/`. Neither implies that every deployment has the
credentials, network access or drivers configured.

## Lake formats read by Engine

| Format | Location | Reads | Not supported | Status |
|---|---|---|---|---|
| **Delta Lake** | A table directory holding `_delta_log/` | The snapshot at one pinned version, from the JSON commits and v1 checkpoints (classic and multipart). Active files become deterministic scan partitions; the version is pinned per query so retries and joins read one snapshot. `COUNT(*)` and planning statistics come from the pinned snapshot, not a scan. | Reader protocol v2: column mapping, deletion vectors and other table features; v2 checkpoint sidecars; unsupported logical types. These are refused by name, not read partially. | Implemented; qualified on ADLS Gen2 (TPC-H SF100 is Delta on the cluster) and run on local disk in the Docker stack. |
| **Iceberg** | A table directory holding `metadata/` | v1 and v2 snapshots from an immutable metadata JSON pointer, with field-ID projection and type promotion; the snapshot is pinned per query. | Delete manifests, equality and position deletes, encrypted tables, name mapping. | Qualified on local storage 2026-09-21 (`docs/qualification/iceberg/local-2026-09-21.md`: a pyiceberg v2 table with appends and a delete, seven statements against its Parquet twin); the ADLS Gen2 read uses the object-store path the Delta reads are qualified on but has not yet run against a table on the cluster. |
| **Parquet** | One file, or a directory of Parquet files | A single object; or a directory in the Hive and Spark layout (what Trino writes), listed once at query time. Hidden entries — any name, or any directory below the root, beginning with `_` or `.`, and zero-byte objects — are skipped; every other object ending in `.parquet` or with no extension is data; anything else is an error naming the object. The first listed file's schema is the table's; every other file must carry the same names, order and types. `key=value` directories are partition columns: Hive-decoded, `__HIVE_DEFAULT_PARTITION__` as NULL, typed by inference (bigint, date, else varchar) or by the table's column list with `partitioned_by = ARRAY['dt']`, appended after the file columns, and pruned by the scan predicate before any file is opened (`files_pruned_by_partition` on the query record). `COUNT(*)` comes from footers. | A file with a differing schema is an error, never cast; a mixed layout (files under different keys or depths) and a key that is also a file column are errors naming the file. | Implemented; qualified for single objects on ADLS Gen2 (ClickBench `hits` is one object of 99,997,497 rows) and run on local disk in the Docker stack; directories and partition columns are implemented with the rule above and covered by the differential sweep on local disk and the in-memory object store, not yet run against a partitioned layout on the cluster. |

A table definition supplies the schema Engine uses to read the files. SQL DDL
can infer columns from a source when the column list is omitted; the platform
registration API requires the columns explicitly. Registration can verify the
definition against the source before activating it.

## Storage

| Storage | Location fields | Credential | Status |
|---|---|---|---|
| **ADLS Gen2** | `account`, `container`, `root_path` | Workload identity on AKS (`AZURE_CLIENT_ID`, `AZURE_TENANT_ID`, `AZURE_FEDERATED_TOKEN_FILE`), or the Azure CLI for local development; the definition carries a credential *reference* (`workload_identity` + a name), never a key. Object identity (ETag or version, with size) is pinned before a footer is read; a replaced object fails closed rather than returning mixed data. | Implemented and qualified. |
| **Local disk** | `base_path` | None. | Implemented and qualified (Docker Compose stack, `KAVEON_DATA_DIR`). |
| **S3** | `bucket`, `region`, `prefix` | The AWS environment provider chain. | Reader and catalog storage type implemented through the shared object-store path; **not qualified** — no live S3 bucket has been read in qualification. |

KaveonDB stores the platform-level catalog-source record and credential
reference. Synchronizing that source publishes its storage definition to the
Engine, whose native catalog owns the queryable catalog, schema, and table
definitions. Local installations can register a directory visible to the
Engine. S3 is implemented but remains unqualified; Studio marks new S3
registration **Coming soon** until a live AWS read is qualified.

### Qualification evidence

The current evidence is deliberately format- and environment-specific:

- ClickBench on AKS verifies a
  14.78 GB Parquet object read from ADLS Gen2 by Kaveon and Trino on the same
  cluster. It does not qualify S3 or Iceberg.
- Iceberg local qualification
  verifies the current snapshot of an Iceberg v2 table on the local Compose
  stack. It does not qualify Iceberg on ADLS Gen2, v1 tables, delete files,
  schema evolution, or S3.
- No live S3 bucket has completed a Kaveon qualification run. S3 therefore
  remains implemented but unqualified.

These are lake-format read qualifications. The Engine can resolve fully
qualified tables from more than one native catalog in a single distributed
plan. A local two-worker Docker gate compared Trino 483 and Kaveon over the
same TPC-H Parquet files registered under separate catalog roots. Its 960,000
row `orders` input joined to `customer` across those catalogs; the five output
rows and schema matched exactly, and partial-aggregate/project tasks ran on
both workers. The reproducible runner is
`engine/qualification/native_multicatalog.py`. This does not
qualify other storage pairings. It also does not establish federation with
registered SQL systems: those still use the platform API's passthrough drivers
and cannot participate in an Engine join.

Table locations are relative to the catalog's container or root path
(`benchmarks/tpch/sf100/lineitem`, `clickbench/hits.parquet`), never URIs.
Credentials live in the Engine's environment; a definition references them by
kind and name, so nothing secret enters a catalog.

## Registering catalogs, schemas and tables

The Engine native catalog stores catalog, schema, and table definitions with
revision checks and publishes active definitions to query planning. Studio
first records a catalog source in KaveonDB; synchronizing it makes the storage
configuration available to Engine. Schemas and tables are then registered in
the Engine catalog. Table registration can verify the location with a read; a
failed verification removes the pending definition and returns the Engine
storage error.

### From the platform API

The platform API (`/api/v1/engine/catalog`) exposes the Engine catalog to
Studio and applies the platform's roles: **Admin** registers catalogs, **Editor** or
above registers schemas and tables, every role reads definitions. It talks to
the Engine over the server-side bridge with the catalog-admin credential; the
browser never holds it.

| Method | Path | Role | Does |
|---|---|---|---|
| `GET` | `/engine/catalog/definitions` | Viewer | Every catalog definition, in every lifecycle state |
| `POST` | `/engine/catalog/definitions` | Admin | Register a catalog: creates the platform source record, activates it and synchronizes it to the Engine in one call |
| `GET`, `POST` | `/engine/catalog/definitions/{catalog_id}/schemas` | Viewer, Editor | List schemas; add one (Draft → Active) |
| `DELETE` | `/engine/catalog/schemas/{schema_id}` | Editor | Remove an empty schema; `If-Match: <revision>` required |
| `GET` | `/engine/catalog/schemas/{schema_id}/tables` | Viewer | List table definitions |
| `POST` | `/engine/catalog/tables` | Editor | Register a table: Draft → Active → `SELECT COUNT(*)` with the result cache bypassed → removed again on failure |
| `GET`, `PUT`, `DELETE` | `/engine/catalog/tables/{table_id}` | Viewer, Editor, Editor | Read; revision-replace; remove — `PUT` and `DELETE` require `If-Match: <revision>` |

A table body names the schema by its id and the columns in supported SQL type names
(`bigint`, `integer`, `smallint`, `tinyint`, `double`, `real`, `boolean`,
`varchar`, `varbinary`, `date`, `timestamp`, `timestamp(3)`, `decimal(p, s)`)
or as Arrow type names and values:

```json
{
  "schema_id": "aks-benchmarks-tpch_sf1",
  "name": "region",
  "location": "tpch/sf1/region",
  "format": "Delta",
  "columns": [
    {"name": "r_regionkey", "type": "bigint", "nullable": false},
    {"name": "r_name", "type": "varchar"},
    {"name": "r_comment", "type": "varchar"}
  ]
}
```

`POST /engine/catalog/tables/{table_id}/analyze` takes `sketches`, `distinct`, `cube` and `columns`. `columns` measures selected dimension cardinalities without reading unrelated columns; `distinct` reads all columns, while `sketches` profiles the full table. The DLM's value index and headline-measure derivation use cardinality for selected dimensions. `distinct` and `columns` are two spellings of the same count and are refused together.

```json
{"columns": ["surface", "platform", "license"]}
```

A table body may also declare the **shape** used to build a cube with `ANALYZE … WITH (cube = true)`. A cube build is refused with `no_shape` if no shape is declared. `dimensions` are axes with a `cap` on distinct values; an axis above its cap is omitted from the build (default 10,000). `measures` name a column and supported aggregates (`sum`, `count`, `min`, `max`, `count_distinct`); `count_distinct` uses a HyperLogLog sketch, which is mergeable but not subtractable. `time` is the single time axis at `day` or `month` grain, with a default cap of 3,660 days or 120 months.

```json
{
  "shape": {
    "dimensions": [{"name": "surface"}, {"name": "region", "cap": 50}],
    "measures": [
      {"column": "actions", "aggregates": ["sum"]},
      {"column": "latency_p75_ms", "aggregates": ["sum", "count"]},
      {"column": "user_id", "aggregates": ["count_distinct"]}
    ],
    "time": {"column": "event_date", "grain": "day"}
  }
}
```

An average is represented by a sum over a count, so its measure declares both. On `PUT`, omitting `shape` retains the current declaration; an explicit `"shape": null` clears it.

The table-registration `POST` returns the active Engine definition and verification —`{"probe": {"rowCount": 5, "elapsedMs": 12, "queryId": "…"}}`. An unreadable
table returns `422` with `{"code": "table_unreadable", "message": "<the
Engine's error>", "removed": true}`. `verify: false` skips the read, for a
location that is known to be empty for now. A catalog body gives the name,
the storage (`{"type": "adls_gen2", "account", "container", "root_path"}`,
`{"type": "local", "base_path"}` or `{"type": "s3", "bucket", "region",
"prefix"}`) and an optional credential reference.

The Engine coordinator also exposes native catalog routes under
`/v1/catalog/definitions`. These use the Engine service credential and
revision checks. See the [HTTP API reference](api.md).

### From Studio

Catalog → **Add schema** on the overview, **Add table** on a schema page.
The sheet asks for the catalog, schema, name, location relative to the catalog
root, format, and columns. **Verify and add** asks Engine to verify the location
and shows the row count and elapsed time, or the storage error. **Remove**
takes the table definition out of the catalog after confirmation; lake files
are not touched. Editors and Administrators see the actions; Viewers and
Analysts see the catalog read-only. Register the storage source under Settings
→ Storage and synchronize it to Engine before adding schemas and tables.

### From SQL DDL and the CLI

Engine SQL DDL and the `kaveon` CLI can create and inspect native catalogs,
schemas, and tables. For example:

```sql
CREATE CATALOG IF NOT EXISTS SalesLake
WITH (storage = 'adls', account = 'account', container = 'lake');
CREATE SCHEMA IF NOT EXISTS SalesLake.reporting;
CREATE TABLE SalesLake.reporting.orders (
  order_id BIGINT NOT NULL,
  total DOUBLE
) WITH (location = 'sales/orders', format = 'parquet');
SHOW CATALOGS;
SHOW SCHEMAS IN SalesLake;
SHOW TABLES IN SalesLake.reporting;
```

Partitioned Parquet directories can declare their partition keys with
`partitioned_by = ARRAY['dt', 'region']`. The keys must match the path keys in
order; partition declarations are refused for Delta and Iceberg because those
formats carry partition metadata themselves. `SHOW CREATE TABLE` renders the
option. See the [CLI guide](../guides/engine-cli.md) for command usage.

## SQL sources on the platform API

These connect through the platform API's drivers for SQL Lab, datasets, charts
and the DLM. They are not native Engine catalogs; a query runs on the selected source. The
API can route a selected source, but the Engine does not yet join across these
sources or across multiple Engine catalogs.

The routing boundary is qualified: only an active native Engine catalog
adapter resolves to Engine execution; Fabric SQL and Azure SQL remain explicit
ODBC passthrough sources. See
`docs/qualification/track1-fabric-passthrough-routing-2026-10-29.md` for the
regression evidence.

SQL Lab's interactive bare `SELECT *` guard is dialect-safe for these sources:
the API keeps the original statement and passes a bounded fetch to the driver
instead of appending Engine-style `LIMIT` syntax to T-SQL sources. PostgreSQL
and MySQL apply their own bounded wrapper, while Fabric SQL and Azure SQL use
the driver's fetch limit. Queries that name columns or provide their own bound
are left unchanged.

| Source | Studio picker | API driver | Authentication | DLM notes |
|---|---|---|---|---|
| Fabric SQL analytics endpoint | Current | `pyodbc` | `DefaultAzureCredential` token | PostgreSQL-specific statistics and HLL profiling are unavailable |
| Fabric SQL warehouse | Current | `pyodbc` | `DefaultAzureCredential` token | Same limitation |
| Azure SQL | Current | `pyodbc` | `DefaultAzureCredential` token | Same limitation |
| PostgreSQL | Legacy / retirement-disabled by default | `psycopg2` (legacy only) | Password or configured Azure token path | Retained only for controlled migration/reconciliation; not an available KaveonDB execution authority when retirement mode is enabled |
| StarRocks | Current | `pymysql` (MySQL protocol) | Username and password | Manifest and precomputation may work; the PostgreSQL statistics and HLL path is unavailable |
| MySQL and MariaDB | API only | `pymysql` | Username and password | Not in Studio's source picker |
| Trino | Registration only | **Target** | None implemented | No executable driver |

## Boundaries

- A SQL-source query executes against one selected external source through the
  platform API. Engine SQL can join fully qualified tables across native
  catalogs; the distributed local-Parquet case is qualified, while mixed
  storage pairings still need qualification. Joining Fabric SQL, Azure SQL or
  another API passthrough source directly with a native lake table is not
  implemented.
- PostgreSQL is a legacy migration connector, not the product metadata or
  transactional authority. In retirement mode its query path is fail-closed;
  deployers should use native Engine catalogs and retain PostgreSQL only for an
  explicitly controlled migration or reconciliation window.
- `POST /api/v1/data-sources/{id}/test` is a stub; first-run setup and the
  metadata-admin probe endpoints perform real connection checks. Table
  registration through the platform is verified by Engine against a real read.
- Connection strings for PostgreSQL, MySQL and StarRocks may contain
  credentials and are stored plaintext in `data_sources`; API responses
  suppress the field. Vault-backed storage is target work. KaveonDB stores catalog-source
  credential references; Engine catalog definitions refer to them by name.
- Fabric and Azure SQL require ODBC Driver 18 in the API runtime.
- SQL Lab lists native Engine catalogs in its source picker where
  `KAVEON_ENGINE_URL` is configured.

`POST /engine/catalog/tables/{table_id}/analyze` takes `sketches`, `distinct`, `cube` and `columns`. `columns` measures selected dimension cardinalities without reading unrelated columns; `distinct` reads all columns, while `sketches` profiles the full table. The DLM's value index and headline-measure derivation use cardinality for selected dimensions. `distinct` and `columns` are two spellings of the same count and are refused together.

```json
{"columns": ["surface", "platform", "license"]}
```

A table body may also declare the **shape** used to build a cube with `ANALYZE … WITH (cube = true)`. A cube build is refused with `no_shape` if no shape is declared. `dimensions` are axes with a `cap` on distinct values; an axis above its cap is omitted from the build (default 10,000). `measures` name a column and supported aggregates (`sum`, `count`, `min`, `max`, `count_distinct`); `count_distinct` uses a HyperLogLog sketch, which is mergeable but not subtractable. `time` is the single time axis at `day` or `month` grain, with a default cap of 3,660 days or 120 months.

```json
{
  "shape": {
    "dimensions": [{"name": "surface"}, {"name": "region", "cap": 50}],
    "measures": [
      {"column": "actions", "aggregates": ["sum"]},
      {"column": "latency_p75_ms", "aggregates": ["sum", "count"]},
      {"column": "user_id", "aggregates": ["count_distinct"]}
    ],
    "time": {"column": "event_date", "grain": "day"}
  }
}
```

An average is represented by a sum over a count, so its measure declares both. On `PUT`, omitting `shape` retains the current declaration; an explicit `"shape": null` clears it.

The table-registration `POST` returns the active Engine definition and verification —the [registration guide](../guides/register-engine-catalog.md), the
[data-source guide](../guides/data-sources.md), [configuration](configuration.md)
and [security](../../SECURITY.md).
