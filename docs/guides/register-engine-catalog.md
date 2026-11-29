# Register a lake catalog

An Engine catalog gives Kaveon a governed name for a storage location. Registration does not copy files or make every object in a container a table. Register the catalog, then register the schemas and tables that users should query.

## Before you begin

- Use an administrator account to add a catalog source.
- Confirm the Engine's configured identity can read the intended storage path. A credential reference selects an identity; it does not grant storage permissions.
- Confirm the source uses a supported file format and protocol. See [Storage and catalogs](../engine/storage-and-catalogs.md) for format boundaries.

## Register the storage source

In Studio, open **Settings → Storage**, choose **New catalog source**, and enter:

- a display name and unique Engine catalog name;
- storage provider, account, container/bucket, and optional root prefix;
- default format for newly registered tables;
- the configured identity or credential reference used by the Engine.

Save the source, then use **Synchronize** to publish its definition to the Engine. Synchronization registers the catalog definition; it does not create a schema or table. The Studio catalog browser and `SHOW CATALOGS` show which catalogs the signed-in principal can discover.

For a standalone Engine, create a catalog with the native SQL interface instead:

```sql
CREATE CATALOG IF NOT EXISTS SalesLake
WITH (
  storage = 'adls',
  account = '<storage-account>',
  container = '<container>',
  root = '<optional-prefix>',
  credential = 'workload-identity:<configured-identity>'
);
```

The SQL example requires the administrator role. Use only the storage types and credential forms configured in the deployment; do not put storage keys, tokens, or client secrets in SQL or catalog definitions.

## Register schemas and tables

Register existing objects from the CLI or SQL. The Engine reads metadata from the location to verify it; an unreadable or unsupported location fails without publishing a usable table.

```sql
CREATE SCHEMA IF NOT EXISTS SalesLake.reporting;

CREATE TABLE IF NOT EXISTS SalesLake.reporting.orders
WITH (
  location = 'reporting/orders',
  format = 'delta'
);

SHOW CREATE TABLE SalesLake.reporting.orders;
DESCRIBE SalesLake.reporting.orders;
```

For Parquet, `location` may identify a file or a supported directory layout. For Delta and Iceberg, the location must identify a table with a supported metadata snapshot. See the [storage reference](../engine/storage-and-catalogs.md) before registering partitioned directories or snapshots with advanced table features.

## Verify access and query

Check the catalog and table names with the CLI or SQL Lab, then run a bounded query:

```sql
SHOW CATALOGS;
SHOW SCHEMAS IN SalesLake;
SHOW TABLES IN SalesLake.reporting;

SELECT *
FROM SalesLake.reporting.orders
LIMIT 10;
```

Catalog visibility and query permission are separate decisions. In a Microsoft Entra deployment, administrators can assign users or groups to the configured Kaveon catalog app role. Direct catalog grants are available for standalone deployments and exceptions. Storage access is still evaluated for the Engine identity when files are read. See [Engine governance](../engine/governance.md).

## Keep product records distinct

The Engine catalog stores query-side catalog and table definitions in coordinator-local SQLite/WAL metadata. Datasets, charts, dashboards, and other Kaveon product records are stored through KaveonDB. Registering a lake catalog does not create datasets or dashboards; those product objects are managed in Studio.

## Restore after a cluster rebuild

The Engine's catalog and table definitions are coordinator metadata; the files
in the lake remain in their registered storage location. Keep the catalog source
manifest and the coordinator metadata volume backed up with the deployment.
After a rebuild, first restore the coordinator metadata volume and verify the
catalog definitions with `SHOW CATALOGS` and `SHOW TABLES`. If that metadata was
not preserved, recreate the catalog and table registrations from the deployment
manifest, then verify each location with a bounded query before reconnecting
Studio datasets. Re-registration restores references to existing data; it does
not restore deleted or changed lake files. See [deployment storage and backup
guidance](self-hosting.md#replacing-the-host).
