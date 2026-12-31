"""Datasets service — port of datasets.service.ts."""

import json
import logging
import re
import threading
import time
import uuid
from datetime import datetime, timezone
from typing import List, Optional
from fastapi import HTTPException
import database.metadata as db
from services import product_outbox, product_post_write_observer, product_shadow_read, product_read_authority, product_store

logger = logging.getLogger(__name__)

VALID_VISIBILITY = {"private", "internal", "published"}
MAX_DATASET_COMPONENTS = 10_000
MAX_DATASET_DOCUMENT_BYTES = 4 * 1024 * 1024

# How many compiled DLM runs one dataset's delete carries with it.
#
# The delete is a single product transaction, and `product_store.transact`
# accepts between 1 and 100 mutations; the definition and the dataset itself
# take two of them. A dataset with more compiled versions than this is
# reported rather than attempted, because `transact` would otherwise refuse
# the whole group with "a product transaction requires between 1 and 100
# mutations" and say nothing about which dataset or why.
MAX_DLM_RUN_CASCADE = 98

_name_index_cache: tuple[float, dict[str, str]] | None = None
_name_index_lock = threading.Lock()


def _observe_post_write(event) -> None:
    try:
        report = product_post_write_observer.observe_dataset(event)
        if report.get("enabled"):
            logger.info("dataset_post_write_verification %s", json.dumps(report, sort_keys=True))
    except Exception as error:
        logger.warning("dataset_post_write_verification_error type=%s", type(error).__name__)


def _expand_columns_from_dimensions(columns: list, dimensions: list) -> list:
    if not dimensions:
        return columns

    dimension_columns = []

    for index, dim in enumerate(dimensions):
        table_name = (dim.get("dimension_table") or "").lower()
        fact_key_original = dim.get("fact_key") or ""
        fact_key_lower = fact_key_original.lower()

        if not table_name or not fact_key_lower:
            continue

        semantic_type = fact_key_original
        if fact_key_lower.endswith("key"):
            semantic_type = fact_key_original[:-3]
        elif fact_key_lower.endswith("id"):
            semantic_type = fact_key_original[:-2]

        existing_col = next(
            (c for c in columns
             if (c.get("table_name") or "").lower() == table_name and bool(c.get("is_dimension"))),
            None
        )

        if existing_col:
            entry = {**existing_col, "semantic_type": semantic_type, "fact_key": fact_key_original, "dimension_index": index}
            dimension_columns.append(entry)
        else:
            join_condition = dim.get("join_condition") or ""
            match = re.search(r"\[([^\]]+)\]\s*$", join_condition)
            column_name = match.group(1) if match else "Value"
            dimension_columns.append({
                "table_name": dim.get("dimension_table"),
                "column_name": column_name,
                "data_type": "varchar(8000)",
                "is_dimension": True,
                "is_metric": False,
                "semantic_type": semantic_type,
                "fact_key": fact_key_original,
                "dimension_index": index,
            })

    non_dimension_columns = [c for c in columns if not c.get("is_dimension")]
    return dimension_columns + non_dimension_columns


def source_binding(value) -> Optional[dict]:
    """The dataset's source binding as stored — `{"kind": "engine", "table_id"}`
    — or None for a warehouse dataset. Anything else in the envelope is not
    a binding."""
    if not isinstance(value, dict):
        return None
    kind, table_id = value.get("kind"), value.get("table_id")
    if kind != "engine" or not isinstance(table_id, str) or not table_id.strip():
        return None
    return {"kind": "engine", "table_id": table_id.strip()}


def _adapt(row: dict) -> dict:
    name = row.get("dataset_name")
    sql_text = None
    source = None
    if row.get("tables_used"):
        try:
            tu = json.loads(row["tables_used"])
            sql_text = tu.get("sql_text")
            source = source_binding(tu.get("source"))
        except Exception:
            pass
    return {
        "id": str(row["id"]),
        "name": name,
        "dataset_name": name,
        "description": row.get("description"),
        "table_name": row.get("fact_table"),
        "schema_name": row.get("schema_name"),
        "database_name": row.get("database_name"),
        "date_column": row.get("date_column"),
        "source": source,
        "sql_text": sql_text,
        "tables_used": row.get("tables_used"),
        "visibility": row.get("visibility") or "internal",
        "created_at": row.get("created_at"),
        "updated_at": row.get("modified_at"),
        "created_by": row.get("created_by"),
        "modified_by": row.get("modified_by"),
        "modified_at": row.get("modified_at"),
        "favorite": row.get("favorite") == 1,
    }


# ── Visibility SQL fragment ────────────────────────────────────────────────────
# Params: @paramR = role string, @paramE = user email
# Replace R and E with actual param indices when building queries.

def _vis_clause(role_idx: int, email_idx: int, alias: str = "d") -> str:
    return (
        f"({alias}.visibility = 'published' "
        f"OR ({alias}.visibility = 'internal' AND @param{role_idx} IN ('Analyst', 'Editor', 'Admin')) "
        f"OR ({alias}.visibility = 'private' AND {alias}.created_by = @param{email_idx}) "
        f"OR @param{role_idx} = 'Admin')"
    )


def _read_name_index(actor: str) -> dict[str, str]:
    """Read every dataset's identity and display name, and nothing else."""
    if product_read_authority.enabled("datasets"):
        documents = [record.get("document") for record
                     in product_store.list_records("dataset", actor, "Admin")]
    else:
        documents = db.query(
            "SELECT id, dataset_name FROM dbo.datasets WHERE id IS NOT NULL"
        )["rows"]
    index: dict[str, str] = {}
    for document in documents:
        if not isinstance(document, dict):
            continue
        identity = str(document.get("id") or "")
        name = document.get("name") or document.get("dataset_name")
        if identity and isinstance(name, str) and name:
            index[identity] = name
    return index


def dataset_name_index(actor: str, *, max_age_seconds: float = 0.0) -> dict[str, str]:
    """Dataset identity → display name for every dataset in the deployment.

    A chart record names its dataset by identity, so a chart read has to resolve
    the name itself. Reading the dataset per chart would be seventy product
    reads on one Library load, so the whole index is read in a single bounded
    call. ``max_age_seconds`` lets a single-record read reuse an index a list
    read already paid for instead of adding a round trip to name one chart;
    a list read passes nothing and always sees current names.

    The index deliberately carries every dataset regardless of its visibility,
    matching the dataset join the PostgreSQL chart queries have always used: a
    caller who can already read the chart can already see which dataset it is
    built on.
    """
    global _name_index_cache
    if max_age_seconds > 0:
        cached = _name_index_cache
        if cached and time.monotonic() - cached[0] < max_age_seconds:
            return cached[1]
    # Read outside the lock: two concurrent misses cost one extra bounded read
    # rather than making every caller queue behind one round trip.
    index = _read_name_index(actor)
    with _name_index_lock:
        _name_index_cache = (time.monotonic(), index)
    return index


def list_datasets(user_email: str, role: str = "Viewer") -> List[dict]:
    if product_read_authority.enabled("datasets"):
        return product_read_authority.list_documents("datasets", user_email, role)
    vis = _vis_clause(1, 0)
    result = db.query(f"""
        SELECT DISTINCT
          d.id, d.dataset_name, d.description, d.fact_table, d.schema_name,
          d.database_name, d.created_at, d.modified_at, d.date_column,
          d.tables_used, d.created_by, d.modified_by, d.visibility,
          CASE WHEN MAX(f.id) IS NOT NULL THEN 1 ELSE 0 END as favorite
        FROM dbo.datasets d
        LEFT JOIN dbo.favorites f
          ON f.object_id = CAST(d.id AS NVARCHAR(255))
          AND f.object_type = 'dataset' AND f.user_email = @param0
        WHERE d.id IS NOT NULL AND {vis}
        GROUP BY d.id, d.dataset_name, d.description, d.fact_table, d.schema_name,
                 d.database_name, d.created_at, d.modified_at, d.date_column,
                 d.tables_used, d.created_by, d.modified_by, d.visibility
        ORDER BY d.modified_at DESC
    """, [user_email, role])
    items = [_adapt(r) for r in result["rows"]]
    try:
        report = product_shadow_read.compare_dataset_list(items, user_email, role)
        if report.get("enabled"):
            logger.info("dataset_list_shadow_read %s", json.dumps(report, sort_keys=True))
    except Exception as error:
        logger.warning("dataset_list_shadow_read_error type=%s", type(error).__name__)
    return items


def _qualified_table(schema_name: Optional[str], table: Optional[str]) -> str:
    """The table a question should be written against, qualified once.

    A default schema (``public`` on PostgreSQL, ``dbo`` on SQL Server) is not
    worth naming, and a table that already carries its schema must not be
    qualified twice.
    """
    raw = (table or "").strip()
    if not raw:
        return "data"
    schema = (schema_name or "").strip()
    if not schema or schema.lower() in {"public", "dbo"} or "." in raw:
        return raw
    return f"{schema}.{raw}"


def _schema_entry(dataset: dict, columns: list, metrics: list) -> dict:
    return {
        "id": str(dataset.get("id")),
        "name": dataset.get("dataset_name") or dataset.get("name"),
        "description": dataset.get("description"),
        "database_name": dataset.get("database_name"),
        "schema_name": dataset.get("schema_name"),
        "table": _qualified_table(
            dataset.get("schema_name"),
            dataset.get("fact_table") or dataset.get("table_name"),
        ),
        "columns": [
            {
                "name": column.get("column_name") or column.get("name"),
                "data_type": column.get("data_type"),
            }
            for column in columns
            if (column.get("column_name") or column.get("name"))
        ],
        "metrics": [
            {
                "name": metric.get("metric_name") or metric.get("name"),
                "expression": metric.get("expression") or metric.get("sql_expression"),
            }
            for metric in metrics
            if (metric.get("metric_name") or metric.get("name"))
        ],
    }


def list_dataset_schemas(user_email: str, role: str = "Viewer") -> List[dict]:
    """Every visible dataset's askable shape — columns and metrics — in one read.

    The chat workbench and the chart editor need the name and type of each
    column and each metric of *every* dataset the caller can see, so a question
    can be routed to the dataset that can answer it. Asked for one dataset at a
    time that is one ``GET /datasets/{id}`` per dataset, and each of those costs
    a document read plus three component reads plus a shadow-read observation —
    so the browser paid that several times over, in parallel, before its
    composer would accept a keystroke.

    This answers the same question once. Where the dataset documents already
    carry their components (KaveonDB read authority) the shape is projected
    straight off the list with no further read; on the SQL authority the
    components come from three bulk reads over the visible set, not three per
    dataset. Nothing here is cached: it is a projection of the dataset
    documents as they are at the moment of the call.
    """
    datasets = list_datasets(user_email, role)
    if not datasets:
        return []

    # KaveonDB read authority returns whole documents, components included.
    if all(isinstance(dataset.get("columns"), list) for dataset in datasets):
        return [
            _schema_entry(dataset, dataset.get("columns") or [], dataset.get("metrics") or [])
            for dataset in datasets
        ]

    ids: list[int] = []
    for dataset in datasets:
        try:
            ids.append(int(dataset["id"]))
        except (KeyError, TypeError, ValueError):
            continue
    if not ids:
        return [_schema_entry(dataset, [], []) for dataset in datasets]

    placeholders = ", ".join(f"@param{index}" for index in range(len(ids)))

    def grouped(table: str, columns: str) -> dict[int, list[dict]]:
        try:
            result = db.query(
                f"SELECT dataset_id, {columns} FROM dbo.{table} "
                f"WHERE dataset_id IN ({placeholders}) ORDER BY dataset_id, id",
                list(ids),
            )
        except Exception as error:
            logger.warning("dataset_schema_bulk_read_error table=%s type=%s",
                           table, type(error).__name__)
            return {}
        buckets: dict[int, list[dict]] = {}
        for row in result["rows"]:
            buckets.setdefault(int(row["dataset_id"]), []).append(row)
        return buckets

    all_columns = grouped("dataset_columns", "table_name, column_name, data_type, is_dimension, is_metric, semantic_type")
    all_metrics = grouped("dataset_metrics", "metric_name, expression, metric_type, format")
    all_dimensions = grouped("dataset_dimensions", "dimension_table, table_name, join_condition, fact_key, join_key, dim_name, display_name")

    entries = []
    for dataset in datasets:
        try:
            did = int(dataset["id"])
        except (KeyError, TypeError, ValueError):
            entries.append(_schema_entry(dataset, [], []))
            continue
        columns = _expand_columns_from_dimensions(
            all_columns.get(did, []), all_dimensions.get(did, []),
        )
        entries.append(_schema_entry(dataset, columns, all_metrics.get(did, [])))
    return entries


def get_dataset_by_id(
    dataset_id: str,
    user_email: Optional[str] = None,
    role: str = "Admin",
) -> Optional[dict]:
    """
    Fetch a dataset by ID.
    role defaults to 'Admin' for internal service calls (e.g. chart rendering)
    that should not be blocked by visibility.  Pass the actual user role when
    called from a user-facing endpoint.
    """
    did = int(dataset_id)

    if product_read_authority.enabled("datasets"):
        document = product_read_authority.read_document(
            "datasets", str(did), user_email, role,
        )
        if document is not None:
            document.setdefault("favorite", False)
        return document

    if user_email:
        vis = _vis_clause(2, 1)
        row = db.query_one(f"""
            SELECT d.id, d.dataset_name, d.description, d.fact_table, d.schema_name,
                   d.database_name, d.created_at, d.modified_at, d.date_column,
                   d.tables_used, d.created_by, d.modified_by, d.visibility,
                   CASE WHEN f.user_email IS NOT NULL THEN 1 ELSE 0 END as favorite
            FROM dbo.datasets d
            LEFT JOIN dbo.favorites f
              ON CAST(d.id AS NVARCHAR(255)) = f.object_id
              AND f.user_email = @param1 AND f.object_type = 'dataset'
            WHERE d.id = @param0 AND d.id IS NOT NULL AND {vis}
        """, [did, user_email, role])
    else:
        row = db.query_one("""
            SELECT id, dataset_name, description, fact_table, schema_name,
                   database_name, created_at, modified_at, date_column,
                   tables_used, created_by, modified_by, visibility, 0 as favorite
            FROM dbo.datasets WHERE id = @param0 AND id IS NOT NULL
        """, [did])

    if not row:
        return None

    dataset = _adapt(row)

    try:
        dims_result = db.query("""
            SELECT dimension_table, table_name, join_condition,
                   fact_key, join_key, dim_name, display_name
            FROM dbo.dataset_dimensions WHERE dataset_id = @param0 ORDER BY id
        """, [did])
        dataset["dimensions"] = dims_result["rows"]
    except Exception:
        dataset["dimensions"] = []

    try:
        cols_result = db.query("""
            SELECT table_name, column_name, data_type, is_dimension, is_metric, semantic_type
            FROM dbo.dataset_columns WHERE dataset_id = @param0 ORDER BY id
        """, [did])
        raw_cols = cols_result["rows"]
    except Exception:
        raw_cols = []

    dataset["columns"] = raw_cols

    try:
        metrics_result = db.query("""
            SELECT metric_name as name, expression, metric_type, format
            FROM dbo.dataset_metrics WHERE dataset_id = @param0 ORDER BY id
        """, [did])
        dataset["metrics"] = metrics_result["rows"]
    except Exception:
        dataset["metrics"] = []

    filters = []
    if row.get("tables_used"):
        try:
            parsed = json.loads(row["tables_used"])
            if isinstance(parsed, dict) and isinstance(parsed.get("filters"), list):
                filters = parsed["filters"]
        except Exception:
            pass
    dataset["filters"] = filters

    if user_email:
        shadow_source = {key: value for key, value in dataset.items() if key != "favorite"}
        try:
            report = product_shadow_read.compare_dataset(shadow_source, user_email, role)
            if report.get("enabled"):
                logger.info("dataset_shadow_read %s", json.dumps(report, sort_keys=True))
        except Exception as error:
            logger.warning("dataset_shadow_read_error type=%s", type(error).__name__)

    dataset["columns"] = _expand_columns_from_dimensions(raw_cols, dataset["dimensions"])

    return dataset


def _bounded_components(value, label: str) -> list[dict]:
    if value is None:
        return []
    if not isinstance(value, list) or len(value) > MAX_DATASET_COMPONENTS:
        raise ValueError(f"Dataset {label} must be a bounded list")
    if any(not isinstance(item, dict) for item in value):
        raise ValueError(f"Dataset {label} entries must be objects")
    return value


def _product_dimensions(value) -> list[dict]:
    result = []
    for dimension in _bounded_components(value, "dimensions"):
        dimension_table = str(dimension.get("dimension_table") or "")
        parts = dimension_table.split(".")
        table_name = str(dimension.get("table_name") or (parts[1] if len(parts) > 1 else parts[0]))
        join_condition = str(dimension.get("join_condition") or "")
        match = re.search(r"\[([^\]]+)\]\.?\s*=\s*.*\[([^\]]+)\]\s*$", join_condition)
        fact_key = str(dimension.get("fact_key") or (match.group(1) if match else ""))
        join_key = str(dimension.get("join_key") or (match.group(2) if match else "Key"))
        dim_name = str(dimension.get("dim_name") or table_name)
        result.append({"dimension_table": dimension_table, "table_name": table_name,
                       "join_condition": join_condition, "fact_key": fact_key,
                       "join_key": join_key, "dim_name": dim_name,
                       "display_name": dimension.get("display_name") or dim_name})
    return result


def _product_columns(value) -> list[dict]:
    return [{"table_name": str(column.get("table_name") or ""),
             "column_name": str(column.get("column_name") or ""),
             "data_type": str(column.get("data_type") or ""),
             "is_dimension": bool(column.get("is_dimension")),
             "is_metric": bool(column.get("is_metric")),
             "semantic_type": column.get("semantic_type")}
            for column in _bounded_components(value, "columns")]


def _product_metrics(value) -> list[dict]:
    return [{"name": metric.get("name"), "expression": metric.get("expression"),
             "metric_type": metric.get("metric_type") or "sum", "format": metric.get("format")}
            for metric in _bounded_components(value, "metrics")]


def _dataset_product_document(data: dict, dataset_id: str, actor: str,
                              prior: dict | None = None) -> dict:
    prior = prior or {}
    name = data.get("name", prior.get("name", prior.get("dataset_name")))
    if not isinstance(name, str) or not name.strip() or len(name) > 255:
        raise ValueError("Dataset name is invalid")
    visibility = data.get("visibility", prior.get("visibility", "internal")) or "internal"
    if visibility not in VALID_VISIBILITY:
        raise ValueError("Dataset visibility is invalid")
    filters = _bounded_components(data.get("filters", prior.get("filters", [])), "filters")
    sql_text = data.get("sql_text", prior.get("sql_text"))
    source = source_binding(data.get("source", prior.get("source")))
    metadata = {"filters": filters}
    if sql_text:
        metadata["sql_text"] = sql_text
    if source:
        metadata["source"] = source
    tables_used = json.dumps(metadata, sort_keys=True, separators=(",", ":"), ensure_ascii=False)
    now = datetime.now(timezone.utc).isoformat().replace("+00:00", "Z")
    owner = str(prior.get("created_by") or actor)
    document = {
        "id": dataset_id, "name": name, "dataset_name": name,
        "description": data.get("description", prior.get("description")),
        "table_name": data.get("table_name", prior.get("table_name", "")) or "",
        "schema_name": data.get("schema_name", prior.get("schema_name", "dbo")) or "dbo",
        "database_name": data.get("database_name", prior.get("database_name", "")) or "",
        "date_column": data.get("date_column", prior.get("date_column")),
        "source": source,
        "sql_text": sql_text, "tables_used": tables_used, "visibility": visibility,
        "created_at": prior.get("created_at") or now, "updated_at": now,
        "created_by": owner, "modified_by": actor, "modified_at": now,
        "dimensions": _product_dimensions(data.get("dimensions", prior.get("dimensions", []))),
        "columns": _product_columns(data.get("columns", prior.get("columns", []))),
        "metrics": _product_metrics(data.get("metrics", prior.get("metrics", []))),
        "filters": filters,
    }
    encoded = json.dumps(document, sort_keys=True, separators=(",", ":"), ensure_ascii=False).encode()
    if len(encoded) > MAX_DATASET_DOCUMENT_BYTES:
        raise ValueError("Dataset document exceeds its byte bound")
    return document


def _new_dataset_id() -> str:
    # Keep the legacy signed-32-bit ID contract so a rollback can replay newly
    # created records into PostgreSQL. KaveonDB create CAS resolves collisions.
    return str(1 + uuid.uuid4().int % 2_147_483_646)


def create_dataset(data: dict, user_id: str, role: str = "Analyst") -> dict:
    if product_read_authority.enabled("datasets"):
        for _attempt in range(5):
            dataset_id = _new_dataset_id()
            document = _dataset_product_document(data, dataset_id, user_id)
            try:
                product_store.transact([
                    product_store.ProductMutation("create", "dataset", dataset_id, document)
                ], product_store.writer(document.get("created_by"), user_id, role), role)
                break
            except HTTPException as error:
                if error.status_code != 409:
                    raise
        else:
            raise RuntimeError("KaveonDB could not allocate a unique dataset ID")
        created = get_dataset_by_id(dataset_id, user_id, "Admin")
        if not created:
            raise RuntimeError("KaveonDB did not return the created dataset")
        return created
    now = datetime.now(timezone.utc).replace(tzinfo=None)
    tu_payload: dict = {"filters": data.get("filters") or []}
    if data.get("sql_text"):
        tu_payload["sql_text"] = data["sql_text"]
    if source_binding(data.get("source")):
        tu_payload["source"] = source_binding(data.get("source"))
    tables_used = json.dumps(tu_payload)

    visibility = data.get("visibility") or "internal"
    if visibility not in VALID_VISIBILITY:
        visibility = "internal"

    name = data["name"]
    with db.transaction() as transaction:
        inserted = transaction.query_one("""
                INSERT INTO datasets (
                  dataset_name, description, fact_table, schema_name, database_name,
                  date_column, tables_used, visibility, created_at, modified_at, created_by, modified_by
                ) VALUES (
                  @param0, @param1, @param2, @param3, @param4,
                  @param5, @param6, @param7, @param8, @param9, @param10, @param11
                )
                RETURNING id
        """, [
            name, data.get("description"), data.get("table_name") or "",
            data.get("schema_name", "dbo"), data.get("database_name", ""),
            data.get("date_column"), tables_used, visibility,
            now, now, user_id, user_id,
        ])
        if not inserted:
            raise RuntimeError("Failed to retrieve created dataset")
        dataset_id = inserted["id"]
        _replace_dimensions(transaction, dataset_id, data.get("dimensions") or [], delete_first=False)
        _replace_columns(transaction, dataset_id, data.get("columns") or [], delete_first=False)
        _replace_metrics(transaction, dataset_id, data.get("metrics") or [], delete_first=False)
        event = product_outbox.enqueue(
            transaction,
            family="datasets",
            operation="create",
            record_id=str(dataset_id),
            payload=_dataset_product_document_from_source(transaction, dataset_id),
            actor=user_id,
            owner=user_id,
        )

    _observe_post_write(event)
    created = get_dataset_by_id(str(dataset_id))
    if not created:
        raise RuntimeError("Failed to retrieve created dataset")
    return created


def _replace_dimensions(transaction, dataset_id: int, dimensions: list, *, delete_first: bool) -> None:
    if delete_first:
        transaction.execute("DELETE FROM dataset_dimensions WHERE dataset_id = @param0", [dataset_id])
    for dim in dimensions:
        parts = (dim.get("dimension_table") or "").split(".")
        dim_table = parts[1] if len(parts) > 1 else parts[0] if parts else ""
        join_match = re.search(r"\[([^\]]+)\]\.?\s*=\s*.*\[([^\]]+)\]\s*$", dim.get("join_condition") or "")
        fact_key = join_match.group(1) if join_match else ""
        join_key = join_match.group(2) if join_match else "Key"
        transaction.execute("""
            INSERT INTO dataset_dimensions (
              dataset_id, dimension_table, table_name, join_condition,
              fact_key, join_key, dim_name, display_name, created_at
            ) VALUES (
              @param0, @param1, @param2, @param3,
              @param4, @param5, @param6, @param7, GETUTCDATE()
            )
        """, [dataset_id, dim.get("dimension_table"), dim_table, dim.get("join_condition"),
               fact_key, join_key, dim_table, dim.get("display_name") or dim_table])


def _replace_columns(transaction, dataset_id: int, columns: list, *, delete_first: bool) -> None:
    if delete_first:
        transaction.execute("DELETE FROM dataset_columns WHERE dataset_id = @param0", [dataset_id])
    for col in columns:
        transaction.execute("""
            INSERT INTO dataset_columns (
              dataset_id, table_name, column_name, data_type,
              is_dimension, is_metric, semantic_type
            ) VALUES (@param0, @param1, @param2, @param3, @param4, @param5, @param6)
        """, [dataset_id, col.get("table_name") or "", col.get("column_name") or "", col.get("data_type") or "",
               bool(col.get("is_dimension")), bool(col.get("is_metric")), col.get("semantic_type")])


def _replace_metrics(transaction, dataset_id: int, metrics: list, *, delete_first: bool) -> None:
    if delete_first:
        transaction.execute("DELETE FROM dataset_metrics WHERE dataset_id = @param0", [dataset_id])
    for metric in metrics:
        transaction.execute("""
                INSERT INTO dataset_metrics (dataset_id, metric_name, expression, metric_type, format)
                VALUES (@param0, @param1, @param2, @param3, @param4)
        """, [dataset_id, metric.get("name"), metric.get("expression"),
               metric.get("metric_type", "sum"), metric.get("format")])


def _dataset_product_document_from_source(transaction, dataset_id: int) -> dict:
    row = transaction.query_one("""
        SELECT id, dataset_name, description, fact_table, schema_name,
               database_name, created_at, modified_at, date_column,
               tables_used, created_by, modified_by, visibility, 0 as favorite
        FROM datasets WHERE id = @param0
    """, [dataset_id])
    if not row:
        raise RuntimeError("Dataset disappeared before outbox capture")
    document = _adapt(row)
    document.pop("favorite", None)
    document["dimensions"] = transaction.query("""
        SELECT dimension_table, table_name, join_condition,
               fact_key, join_key, dim_name, display_name
        FROM dataset_dimensions WHERE dataset_id = @param0 ORDER BY id
    """, [dataset_id])["rows"]
    document["columns"] = transaction.query("""
        SELECT table_name, column_name, data_type, is_dimension, is_metric, semantic_type
        FROM dataset_columns WHERE dataset_id = @param0 ORDER BY id
    """, [dataset_id])["rows"]
    document["metrics"] = transaction.query("""
        SELECT metric_name as name, expression, metric_type, format
        FROM dataset_metrics WHERE dataset_id = @param0 ORDER BY id
    """, [dataset_id])["rows"]
    document["filters"] = []
    if row.get("tables_used"):
        try:
            metadata = json.loads(row["tables_used"])
            if isinstance(metadata, dict) and isinstance(metadata.get("filters"), list):
                document["filters"] = metadata["filters"]
        except (TypeError, json.JSONDecodeError):
            pass
    return document


def update_dataset(dataset_id: str, data: dict, user_id: str,
                   role: str = "Analyst") -> Optional[dict]:
    if product_read_authority.enabled("datasets"):
        current = product_store.read("dataset", dataset_id, user_id, "Admin")
        if current is None:
            return None
        revision, document = current.get("revision"), current.get("document")
        if type(revision) is not int or revision < 1 or not isinstance(document, dict):
            raise RuntimeError("KaveonDB returned invalid dataset revision state")
        updated = _dataset_product_document(data, dataset_id, user_id, document)
        # A dataset the platform seeded is owned by the `system` sentinel, and
        # the Engine wants the owner to be the principal writing it. `writer`
        # is the reconciliation charts and dashboards already use: a steward's
        # write to seeded content is made as the sentinel, so it is accepted
        # and the dataset stays seeded instead of becoming the editor's. Written
        # as the caller for anything a real person owns.
        product_store.transact([
            product_store.ProductMutation("update", "dataset", dataset_id, updated, revision)
        ], product_store.writer(document.get("created_by"), user_id, role), role)
        return get_dataset_by_id(dataset_id, user_id, "Admin")
    existing = get_dataset_by_id(dataset_id)
    if not existing:
        return None

    now = datetime.now(timezone.utc).replace(tzinfo=None)
    updates, params, i = [], [], 0
    did = int(dataset_id)

    for field_name, col in [("name", "dataset_name"), ("description", "description"),
                             ("table_name", "fact_table"), ("schema_name", "schema_name"),
                             ("database_name", "database_name"), ("date_column", "date_column")]:
        if field_name in data:
            updates.append(f"{col} = @param{i}"); params.append(data[field_name]); i += 1

    if "visibility" in data:
        vis = data["visibility"] if data["visibility"] in VALID_VISIBILITY else "internal"
        updates.append(f"visibility = @param{i}"); params.append(vis); i += 1

    # `tables_used` also carries the server-owned virtual dataset SQL.  Merge
    # an update into its JSON envelope so a filter-only seed refresh cannot
    # silently turn a virtual Engine dataset into an empty physical source.
    if "filters" in data or "sql_text" in data or "source" in data:
        try:
            table_metadata = json.loads(existing.get("tables_used") or "{}")
        except (TypeError, json.JSONDecodeError):
            table_metadata = {}
        if not isinstance(table_metadata, dict):
            table_metadata = {}
        if "filters" in data:
            table_metadata["filters"] = data["filters"] or []
        if "sql_text" in data:
            if data["sql_text"]:
                table_metadata["sql_text"] = data["sql_text"]
            else:
                table_metadata.pop("sql_text", None)
        if "source" in data:
            if source_binding(data["source"]):
                table_metadata["source"] = source_binding(data["source"])
            else:
                table_metadata.pop("source", None)
        updates.append(f"tables_used = @param{i}")
        params.append(json.dumps(table_metadata)); i += 1

    updates.append(f"modified_at = @param{i}"); params.append(now); i += 1
    updates.append(f"modified_by = @param{i}"); params.append(user_id); i += 1
    params.append(did)
    with db.transaction() as transaction:
        locked = transaction.query_one(
            "SELECT id, modified_at FROM datasets WHERE id = @param0 FOR UPDATE", [did]
        )
        if not locked:
            return None
        if str(locked.get("modified_at")) != str(existing.get("modified_at")):
            raise HTTPException(409, "Dataset changed concurrently; reload before retrying")
        transaction.execute(f"UPDATE datasets SET {', '.join(updates)} WHERE id = @param{i}", params)

        if "dimensions" in data and isinstance(data["dimensions"], list):
            _replace_dimensions(transaction, did, data["dimensions"], delete_first=True)
        if "columns" in data and isinstance(data["columns"], list):
            _replace_columns(transaction, did, data["columns"], delete_first=True)
        if "metrics" in data and isinstance(data["metrics"], list):
            _replace_metrics(transaction, did, data["metrics"], delete_first=True)

        event = product_outbox.enqueue(
            transaction,
            family="datasets",
            operation="update",
            record_id=str(did),
            payload=_dataset_product_document_from_source(transaction, did),
            actor=user_id,
            owner=existing["created_by"],
        )

    _observe_post_write(event)
    return get_dataset_by_id(dataset_id)


def _compiled_dlm_cascade(dataset_id: str, actor: str) -> list:
    """The deletes that must accompany this dataset's own, references first.

    The product catalog derives typed references from each record's document
    and refuses to delete a record another record still points at. Compiled
    DLM context is two such records: a ``dlm_definition`` whose own ID must
    equal the dataset ID and which references the dataset, and one
    ``dlm_run`` per compiled version, each referencing that definition
    (``engine/crates/server/src/transaction_api.rs`` derives both). So a
    dataset that had ever been compiled could not be deleted at all — the
    Engine answered

        invalid transaction: product record 'dlm_definition/<id>'
        references missing 'dataset/<id>'

    — which reached the Studio as a failure to delete the dataset with
    nothing to say that its DLM context was what held it.

    Unlike a chart over the same dataset, these are not someone's content to
    be asked about: nobody chose them, nobody can clear them from the UI, and
    they describe a dataset that is about to stop existing. So the delete
    clears them rather than refusing, the way a favorite or a recents entry is
    cleared.

    Returned in reference order — every run, then the definition — and meant
    for the same transaction as the dataset itself, so there is never a moment
    in which a run names a definition that is gone.
    """
    runs: list[tuple[str, int]] = []
    for record in product_store.list_records("dlm_run", actor, "Admin"):
        document = record.get("document")
        if not isinstance(document, dict) \
                or str(document.get("definition_id") or "") != str(dataset_id):
            continue
        identity, revision = str(record.get("id") or ""), record.get("revision")
        if not identity or type(revision) is not int or revision < 1:
            raise RuntimeError("KaveonDB returned an invalid DLM run delete state")
        runs.append((identity, revision))
    if len(runs) > MAX_DLM_RUN_CASCADE:
        raise RuntimeError(
            f"Dataset {dataset_id} has {len(runs)} compiled DLM runs, more than "
            f"the {MAX_DLM_RUN_CASCADE} one delete can carry"
        )
    mutations = [
        product_store.ProductMutation("delete", "dlm_run", identity,
                                      expected_revision=revision)
        for identity, revision in sorted(runs)
    ]
    definition = product_store.read("dlm_definition", str(dataset_id), actor, "Admin")
    if definition is not None:
        revision = definition.get("revision")
        if type(revision) is not int or revision < 1:
            raise RuntimeError("KaveonDB returned an invalid DLM definition delete state")
        mutations.append(product_store.ProductMutation(
            "delete", "dlm_definition", str(dataset_id), expected_revision=revision))
    return mutations


def delete_dataset(dataset_id: str, user_id: str) -> bool:
    if product_read_authority.enabled("datasets"):
        current = product_store.read("dataset", dataset_id, user_id, "Admin")
        if current is None:
            return False
        revision = current.get("revision")
        if type(revision) is not int or revision < 1:
            raise RuntimeError("KaveonDB returned invalid dataset revision state")
        product_store.transact(
            _compiled_dlm_cascade(dataset_id, user_id) + [
                product_store.ProductMutation("delete", "dataset", dataset_id,
                                              expected_revision=revision)
            ], user_id, "Analyst")
        return True
    did = int(dataset_id)
    with db.transaction() as transaction:
        existing = transaction.query_one(
            "SELECT id, created_by FROM datasets WHERE id = @param0 FOR UPDATE", [did]
        )
        if not existing:
            return False
        chart_refs = transaction.query_one(
            "SELECT COUNT(*) AS count FROM charts WHERE dataset_id = @param0", [did]
        )
        if chart_refs and int(chart_refs.get("count") or 0) > 0:
            raise HTTPException(
                409,
                "Delete dependent charts before deleting this dataset",
            )
        deleted = transaction.execute("DELETE FROM datasets WHERE id = @param0", [did]) > 0
        event = product_outbox.enqueue(
            transaction,
            family="datasets",
            operation="delete",
            record_id=str(did),
            payload={"id": str(did), "deleted": True},
            actor=user_id,
            owner=existing["created_by"],
        )
    _observe_post_write(event)
    return deleted


def count_datasets() -> int:
    if product_read_authority.enabled("datasets"):
        return len(product_read_authority.list_documents("datasets", "kaveon-system", "Admin"))
    result = db.query_one("SELECT COUNT(*) as count FROM datasets")
    return result.get("count") or 0
