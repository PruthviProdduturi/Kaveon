"""SQL router — /api/v1/sql."""

import hashlib
import logging
import os
import re
import json
import threading
import time
import uuid
from fastapi import APIRouter, BackgroundTasks, Request, Response, HTTPException, Query, Depends
from config import settings
from middleware.auth import require_auth, require_user_context, UserContext
from middleware.permissions import require_min_role
from middleware.rate_limit import sql_execute_limiter
from middleware.demo import allowed_in_demo, statement_route
from models.sql import SqlGenerateBody, SqlExecuteBody
import services.datasets as datasets_svc
import services.query_history as history_svc
from services.query_generator import build_chart_preview_query, build_distinct_filter_values_query
from services.sql_table_extractor import extract_tables_from_sql
from services.sql_guard import assert_no_platform_tables, assert_read_only
from services import engine_cube_rewrite
import database.pool as pool
from database.connectors import execute_registered_source
import database.metadata as meta_db
from services import postgresql_retirement_runtime, product_read_authority

router = APIRouter()
# A lost history row, and a failed statement, are reported through the
# application log rather than to stdout: a print in a request path does not
# reach the deployed log pipeline, and these lines carried the caller's SQL,
# the database name and the driver's raw message — which can quote a DSN —
# into container output.
logger = logging.getLogger(__name__)

MAX_RESULT_ROWS = 5000   # the most any Studio surface renders from one statement

# A choropleth draws at most one region per map feature, and the largest map
# Kaveon ships has 215 of them (`studio/public/geo/world.json`; usa.json has
# 52, nyc.json has 5). A cap of 1,000 therefore cannot truncate a map that was
# ever drawable, while a result above it has at least 785 values no map can
# show -- and those rows were being transferred, parsed and handed to ECharts
# only to be collapsed onto regions that already had a value.
MAX_GEOGRAPHIC_ROWS = 1000

# Chart types that render onto a map's features.
GEOGRAPHIC_CHART_TYPES = {"world_map", "map", "choropleth"}
NO_CACHE = {"Cache-Control": "no-cache, no-store, must-revalidate", "Pragma": "no-cache", "Expires": "0"}

# ── Query result cache ──────────────────────────────────────────────────────
# Keyed by SHA-256(database + sql_text). Entries expire after their TTL.
_QUERY_CACHE: dict[str, dict] = {}
_QUERY_CACHE_LOCK = threading.Lock()

def _cache_key(database: str, sql_text: str, *, actor: str = "", role: str = "",
               source_fingerprint: str = "", row_limit: int | None = None) -> str:
    """Key a result by its caller-visible execution scope and output bound."""
    scope = json.dumps(
        [database, sql_text, actor, role, source_fingerprint, row_limit],
        ensure_ascii=False, separators=(",", ":"),
    )
    return hashlib.sha256(scope.encode("utf-8")).hexdigest()


def _registered_source_cache_digest(database: str, actor: str, role: str) -> str:
    """Revalidate a registered source before serving its cached query result.

    The full resolved source includes credentials. It is hashed immediately and
    only the digest enters the cache key; neither the credential nor the source
    endpoint is retained in the result-cache entry.
    """
    source_definition = pool._resolve_data_source(database, actor, role)
    if source_definition is None:
        raise HTTPException(
            status_code=400,
            detail=f"No active data source named '{database}'. Register it under Sources, or name an Engine catalog.",
        )
    canonical = json.dumps(source_definition, sort_keys=True, ensure_ascii=False, default=str)
    return hashlib.sha256(canonical.encode("utf-8")).hexdigest()

def _cache_get(key: str, ttl: int) -> dict | None:
    with _QUERY_CACHE_LOCK:
        entry = _QUERY_CACHE.get(key)
    if entry and (time.time() - entry["ts"]) < ttl:
        return entry["result"]
    return None

def _cache_set(key: str, result: dict) -> None:
    with _QUERY_CACHE_LOCK:
        # Evict stale entries if cache exceeds 500 items
        if len(_QUERY_CACHE) >= 500:
            now = time.time()
            stale = [k for k, v in list(_QUERY_CACHE.items()) if now - v["ts"] > 3600]
            for k in stale[:200]:
                _QUERY_CACHE.pop(k, None)
        _QUERY_CACHE[key] = {"result": result, "ts": time.time()}

# ── Async job store ─────────────────────────────────────────────────────────
_ASYNC_JOBS: dict[str, dict] = {}
_ASYNC_JOBS_LOCK = threading.Lock()

def _async_job_run(
    job_id: str, data: SqlExecuteBody, user_id: str, role: str = "Analyst"
) -> None:
    with _ASYNC_JOBS_LOCK:
        job = _ASYNC_JOBS.get(job_id)
        if not user_id or not job or job.get("owner") != user_id or job.get("status") != "running":
            return
        cancel_event = job.setdefault("cancel_event", threading.Event())

    def finish(outcome: dict) -> None:
        with _ASYNC_JOBS_LOCK:
            # DELETE can remove the job while the database call is in flight.
            # Never recreate its result or overwrite a replacement job.
            if _ASYNC_JOBS.get(job_id) is job:
                job.update(outcome, finished_at=time.time())

    start_time = int(time.time() * 1000)
    try:
        # Keep detached SQL on the same registered-source boundary and result
        # contract as synchronous execution. The actor is required to resolve
        # a KaveonDB source after the legacy metadata store is retired.
        hard_limit = (
            min(max(1, int(data.row_limit)), MAX_RESULT_ROWS)
            if data.row_limit else MAX_RESULT_ROWS
        )
        if (data.chart_type or "").lower() in GEOGRAPHIC_CHART_TYPES:
            hard_limit = min(hard_limit, MAX_GEOGRAPHIC_ROWS)
        result = execute_registered_source(
            data.sql_text,
            data.database,
            max_rows=hard_limit,
            cancel_event=cancel_event,
            actor=user_id,
            role=role,
        )
        duration_ms = int(time.time() * 1000) - start_time
        resolved_tables = data.tables_used or json.dumps(
            extract_tables_from_sql(data.sql_text)
        )
        try:
            history_svc.create_history({
                "sql_text": data.sql_text, "duration_ms": duration_ms,
                "row_count": result.get("row_count") or 0, "status": "success",
                "trigger_source": canonical_source(data.source or ""),
                "tables_used": resolved_tables, "run_context": "{}",
                "dataset_id": data.dataset_id,
                "started_at": start_time,
            }, user_id)
        except Exception as history_error:
            logger.warning("query_history_write_failed type=%s", type(history_error).__name__)
        finish({
            "status": "success",
            "columns": result.get("columns") or [],
            "rows": result.get("rows") or [],
            "duration_ms": duration_ms,
            "truncated": bool(result.get("truncated")),
        })
    except Exception as e:
        duration_ms = int(time.time() * 1000) - start_time
        finish({"status": "error", "error": str(e), "duration_ms": duration_ms})

_CANONICAL_SOURCE = {
    "dashboard": "dashboard-chart",
    "dashboard-chart": "dashboard-chart",
    "chart-builder": "chart-builder",
    "chart-builder-filter": "chart-builder-filter",
    "dashboard-filter": "dashboard-filter",
    "dataset-preview": "dataset-preview",
    "dataset-filter": "dataset-filter",
    "lab": "lab",
}


def canonical_source(raw: str) -> str:
    return _CANONICAL_SOURCE.get((raw or "").lower(), raw or "chart-builder")


def _engine_source_for_catalog(catalog: str) -> dict | None:
    """Resolve a catalog name through the active server-side source registry.

    Browser requests name a logical catalog only.  They never supply an Engine
    URL, credential, or source definition, and inactive/deleted sources cannot
    be used for chart execution.
    """
    if not catalog:
        return None
    if catalog == "KaveonDB":
        from services import engine_bridge
        listed = engine_bridge.catalogs("kaveon-system", "Admin") or {}
        if "KaveonDB" in (listed.get("catalogs") or []):
            return {"id": "kaveondb", "engine_catalog": "KaveonDB"}
    # A PostgreSQL-free local Docker installation uses the Engine catalog
    # registry as its source registry.  The product authority is still the
    # source of datasets/charts, but it must not require a duplicate catalog
    # source row just to execute those local datasets.  Hosted deployments
    # remain fail-closed on the explicit source registry below.
    if os.getenv("KAVEON_LOCAL_PRODUCT_MODE", "").strip().lower() == "true":
        from services import engine_bridge
        listed = engine_bridge.catalogs("kaveon-system", "Admin") or {}
        if catalog in (listed.get("catalogs") or []):
            return {"id": catalog.casefold(), "engine_catalog": catalog}
    if product_read_authority.enabled("sources"):
        for source in product_read_authority.list_documents("sources", "kaveon-system", "Admin"):
            if (source.get("source_kind") == "catalog"
                    and source.get("catalog_identity") == catalog
                    and source.get("lifecycle") == "active"
                    and source.get("adapter_type") == "native"):
                return {"id": source.get("source_id") or source.get("id"), "engine_catalog": catalog}
        return None
    return meta_db.query_one(
        "SELECT id, engine_catalog FROM catalog_sources "
        "WHERE engine_catalog = @param0 AND lifecycle = 'active' AND adapter_type = 'native'",
        [catalog],
    )


def _is_engine_catalog(catalog: str) -> bool:
    return _engine_source_for_catalog(catalog) is not None


def _engine_result_rows(result: dict) -> tuple[list[str], list[list]]:
    """Normalize the Engine statement response to the chart renderer contract."""
    raw_columns = result.get("columns") or []
    columns = [
        column.get("name", "") if isinstance(column, dict) else str(column)
        for column in raw_columns
    ]
    rows: list[list] = []
    for row in result.get("data") or result.get("rows") or []:
        if isinstance(row, dict):
            rows.append([row.get(column) for column in columns])
        elif isinstance(row, (list, tuple)):
            rows.append(list(row))
        else:
            rows.append([row])
    return columns, rows


def _engine_history_fields(result: dict) -> dict:
    """Extract only the Engine's authoritative identifier and query record."""
    details = result.get("query_details")
    return {
        "engine_query_id": result.get("id"),
        **({"engine_details": details} if isinstance(details, dict) else {}),
    }


def _cancel_tag(ctx: UserContext, cancel_token):
    """The Engine tag for a caller-supplied cancel token.

    The token comes from the browser, so it is never the tag itself: the tag is
    derived from the caller's identity too, which keeps one principal's tokens
    from naming -- and so cancelling -- another principal's statements,
    whatever the client sends.
    """
    if not cancel_token:
        return None
    seed = ctx.email + chr(0) + cancel_token
    return "kaveon-api:cancel:" + hashlib.sha256(seed.encode()).hexdigest()


def _execute_engine_read_only(sql_text: str, catalog: str, ctx: UserContext,
                              schema: str | None = None,
                              cancel_token: str | None = None,
                              timeout: int | None = None,
                              settings: dict | None = None) -> dict:
    """Run a read-only statement within one catalog selected by the server.

    `settings` is the Engine's per-request settings object, forwarded only
    when a caller chose one, so a caller that does not stays exactly as it was.
    """
    from routers.lab import _engine_query
    from services.engine_bridge import execute

    scoped_sql = _engine_query(sql_text, catalog)
    chosen = {}
    if timeout is not None:
        chosen["timeout"] = timeout
    if settings is not None:
        chosen["settings"] = settings
    return execute(scoped_sql, catalog, ctx.email, ctx.role, schema,
                   tag=_cancel_tag(ctx, cancel_token), **chosen)


def _engine_chart_settings(sql_text: str) -> dict | None:
    """The Engine settings a chart statement runs under, or None for the
    Engine's own defaults.

    A distinct count is the one aggregate the cube cannot answer exactly: it
    holds a HyperLogLog sketch per cell, and the Engine reads it only under
    `approximate`. A dashboard breakdown of distinct users is allowed to be an
    estimate — the product decision — so a chart statement that asks for one
    is run that way, and the response says the answer is approximate. The
    statement is read by the lexer in services.engine_cube_rewrite, so the
    words inside a literal or inside a longer identifier do not count.

    This is the same mechanism and the same setting the DLM chooses for an
    approximate metric (`api/dlm/engine.py`, `_engine_settings`); nothing
    about the statement text changes.
    """
    if not engine_cube_rewrite.counts_distinct(sql_text):
        return None
    return {"approximate": True}


def _engine_approximate(result: dict) -> bool:
    """Whether the Engine answered any of this statement's outputs from a
    sketch rather than exactly.

    The Engine names what it estimated on the query record it keeps
    (`execution.approximate`); this is its own word on the matter, not an
    inference from the statement. The DLM reads the same field and reports it
    to its clients as `approx`, so the chart path spells it the same way.
    """
    details = result.get("query_details")
    execution = details.get("execution") if isinstance(details, dict) else None
    notes = execution.get("approximate") if isinstance(execution, dict) else None
    return bool(notes)


# ── Cube-shaped chart statements ────────────────────────────────────────────
# The Engine answers a cube-shaped aggregate from precomputed cells instead of
# scanning the table, and a chart statement routinely falls outside that match
# for one of two reasons.  An ORDER BY or a LIMIT disqualifies it, and a
# breakdown carries both — so the statement is issued without those clauses and
# finished here over the handful of rows a breakdown returns.  An AVG is not a
# cell the cube holds, so it is reissued as the sum and count that are, which
# is why a KPI tile's ungrouped average qualifies although it has no clause to
# remove.  services.engine_cube_rewrite owns the rule for which statements
# qualify, and reduces the rows that come back to the ones the caller asked
# for.

# The most rows the rewrite will order in the API.  A grouped result wider
# than this is already past what any Studio surface renders, so the rewrite is
# only ever used where the unordered result would itself have been renderable;
# a wider one is discarded and the caller's own statement runs unchanged.
ENGINE_CUBE_ROW_CAP = MAX_RESULT_ROWS

# How long the rewritten statement may take before the rewrite is abandoned.
# A cube answer over a 504M-row table completes in about 0.15 s of Engine
# time, so this leaves a wide margin for admission queueing and transport
# while staying a small fraction of what the sorted form costs.  A statement
# that cannot finish inside it is scanning — which is what the rewrite had
# nothing to offer — and it is cancelled on the Engine before the original
# statement runs.
ENGINE_CUBE_PROBE_SECONDS = 5

# Rewrites that over-ran the row cap, could not be ordered here, or did not
# complete.  Dashboards re-run the same statements continuously, so retrying a
# rewrite that has already been shown not to pay would add its cost to every
# refresh.  An entry only ever removes the rewrite, never changes a result.
_ENGINE_CUBE_DECLINED: dict[str, float] = {}
_ENGINE_CUBE_DECLINED_LOCK = threading.Lock()
_ENGINE_CUBE_DECLINED_TTL = 300


def _engine_cube_key(catalog: str, statement: str, settings: dict | None) -> str:
    """The decline memo's key: the statement as it would be issued, and the
    settings it would be issued under.  The same statement run exact and run
    approximate is not the same work, and a decline of one must never suppress
    the other."""
    return _cache_key(catalog, json.dumps(settings, sort_keys=True) + "\x00" + statement)


def _engine_cube_declined(key: str) -> bool:
    with _ENGINE_CUBE_DECLINED_LOCK:
        declined_at = _ENGINE_CUBE_DECLINED.get(key)
    return declined_at is not None and (time.time() - declined_at) < _ENGINE_CUBE_DECLINED_TTL


def _decline_engine_cube(key: str) -> None:
    now = time.time()
    with _ENGINE_CUBE_DECLINED_LOCK:
        for stale in [k for k, at in list(_ENGINE_CUBE_DECLINED.items())
                      if now - at >= _ENGINE_CUBE_DECLINED_TTL]:
            _ENGINE_CUBE_DECLINED.pop(stale, None)
        _ENGINE_CUBE_DECLINED[key] = now


def _execute_engine_chart_statement(
        sql_text: str, catalog: str, ctx: UserContext, schema: str | None,
        cancel_token: str | None) -> tuple[dict, tuple[list, list] | None]:
    """Run one chart statement, letting the Engine's cube answer it when the
    statement's averages, ordering and limit can be applied here instead.

    Returns the Engine result and, when the rewrite was used, the columns and
    rows the caller's own statement would have returned; None means the caller
    reads them out of the result as it always has.
    """
    # Decided once, from the caller's own statement, and used for the rewrite
    # and for the fallback alike: a chart must not report one number when the
    # rewrite answers and a different one when it does not.
    settings = _engine_chart_settings(sql_text)
    chosen = {} if settings is None else {"settings": settings}
    rewrite = engine_cube_rewrite.plan(sql_text)
    if rewrite is None:
        return _execute_engine_read_only(sql_text, catalog, ctx, schema,
                                         cancel_token=cancel_token, **chosen), None
    declined_key = _engine_cube_key(catalog, rewrite.statement, settings)
    if not _engine_cube_declined(declined_key):
        try:
            result = _execute_engine_read_only(
                rewrite.statement, catalog, ctx, schema,
                cancel_token=cancel_token, timeout=ENGINE_CUBE_PROBE_SECONDS,
                **chosen)
        except HTTPException as error:
            # A refusal or an exhausted admission queue is the Engine's answer
            # to the caller's statement too: report it rather than spending a
            # second attempt on the same refusal.
            if error.status_code in {403, 429}:
                raise
            _decline_engine_cube(declined_key)
        else:
            columns, rows = _engine_result_rows(result)
            finished = (engine_cube_rewrite.finish_rows(columns, rows, rewrite)
                        if len(rows) <= ENGINE_CUBE_ROW_CAP else None)
            if finished is not None:
                return result, finished
            _decline_engine_cube(declined_key)
    return _execute_engine_read_only(sql_text, catalog, ctx, schema,
                                     cancel_token=cancel_token, **chosen), None


def _assert_engine_execute_permission(data: SqlExecuteBody, ctx: UserContext) -> None:
    """Allow demo viewers only on explicitly selected Engine catalogs."""
    if ctx.role == "Viewer" and data.database in settings.demo_query_catalogs():
        return
    from middleware.permissions import ROLE_LEVELS
    if ROLE_LEVELS.get(ctx.role, 0) < ROLE_LEVELS["Analyst"]:
        raise HTTPException(
            status_code=403,
            detail={"code": "forbidden", "message": "Analyst role required to execute queries."},
        )


@router.post("/sql/generate")
@allowed_in_demo
def generate_sql(data: SqlGenerateBody, ctx: UserContext = Depends(require_user_context)):
    allowed = settings.demo_query_catalogs() if ctx.role == "Viewer" else ()
    if ctx.role == "Viewer" and not allowed:
        raise HTTPException(403, detail="Analyst role required to generate SQL")
    dataset_id = data.dataset_id
    chart_type = data.chart_type
    config = data.config

    dataset = datasets_svc.get_dataset_by_id(str(dataset_id), ctx.email, ctx.role)
    if not dataset:
        raise HTTPException(status_code=400, detail="Dataset not found")

    if ctx.role == "Viewer":
        catalog = dataset.get("database_name")
        source = _engine_source_for_catalog(catalog) if catalog in allowed else None
        if not source or source.get("engine_catalog") != catalog:
            raise HTTPException(403, detail="Dataset outside the demo catalogs")

    dimensions = [
        {
            "table": dim.get("dimension_table") or dim.get("table_name"),
            "factKey": dim.get("fact_key"),
            "dimKey": dim.get("join_key"),
            "semanticColumns": [],
        }
        for dim in (dataset.get("dimensions") or [])
    ]

    table_name = dataset.get("table_name") or ""
    datasource = (
        f"{dataset['schema_name']}.{table_name}"
        if dataset.get("schema_name") and table_name
        else table_name
    )

    # Resolve the target dialect so date grain/format SQL is generated correctly.
    # Engine has its own portable DataFusion dialect. It shares LIMIT/INTERVAL
    # with PostgreSQL but does not accept PostgreSQL's ``expression::type`` cast.
    engine_catalog = _is_engine_catalog(dataset.get("database_name") or "")
    if engine_catalog and dataset.get("dimensions"):
        raise HTTPException(422, detail="Engine datasets do not support dimension joins")
    db_type = "kaveon" if engine_catalog else "fabric_sql"
    if db_type != "kaveon":
        try:
            db_type = pool.get_connection_pool(dataset.get("database_name")).db_type
        except Exception:
            pass

    # The dataset's own row predicates, ahead of whatever the chart config
    # filters on. They say which rows belong to this dataset at all -- a
    # published dimension usually mixes members with totals, and the
    # aggregates are only separable by a column that is null for them -- so a
    # chart must not be able to drop them by clearing its own filters. Applied
    # here as well as on the ask path, because the two assemble their
    # statements separately and a predicate honoured by only one would make a
    # chart and an answer disagree about the same dataset.
    row_filters = [clause for clause in (dataset.get("row_filters") or [])
                   if isinstance(clause, dict) and isinstance(clause.get("column"), str)
                   and clause.get("column").strip()]

    # Configuration controls visualization operations only.  The data source
    # and any virtual SQL are durable dataset metadata, never browser input.
    params = {
        **config,
        "filters": row_filters + list(config.get("filters") or []),
        "datasource": datasource,
        "sql_text": dataset.get("sql_text") or "",
        "dimensions": dimensions,
        "columns": dataset.get("columns") or [],
        "database_name": dataset.get("database_name"),
        "engine_virtual_source": engine_catalog,
        "engine_source": engine_catalog,
        "db_type": db_type,
        # The generator could not tell a map from a table, so it could not
        # bound one differently.
        "chart_type": chart_type,
    }

    sql_text = build_chart_preview_query(params)
    if not sql_text:
        raise HTTPException(status_code=400, detail="Failed to generate SQL from configuration")

    tables_used = [dataset.get("table_name") or datasource]
    for d in dimensions:
        if d.get("table") and d["table"] not in tables_used:
            tables_used.append(d["table"])

    return {"sql_text": sql_text, "tables_used": tables_used, "warnings": []}


@router.get("/sql/distinct-filter-values")
def distinct_filter_values(
    response: Response,
    dataset_id: str = Query(...), column: str = Query(...),
    fact_key: str = Query(default=None),
    limit: int = Query(default=100),
    source: str = Query(default=None),
    chart_id: str = Query(default=None),
    dashboard_id: str = Query(default=None),
    filters: str = Query(default=None),   # JSON list of sibling filters that narrow this column
    ctx: UserContext = Depends(require_user_context),
):
    response.headers.update(NO_CACHE)
    user_id = ctx.email
    row_limit = min(limit, 500)

    # Cascading filters — other active filters on the same dataset that narrow the
    # returned distinct values. Sent JSON-encoded; malformed input is ignored.
    narrow_filters: list = []
    if filters:
        try:
            parsed = json.loads(filters)
            if isinstance(parsed, list):
                narrow_filters = [f for f in parsed if isinstance(f, dict)]
        except Exception:
            narrow_filters = []

    dataset = datasets_svc.get_dataset_by_id(dataset_id, ctx.email, ctx.role)
    if not dataset:
        raise HTTPException(status_code=400, detail="Dataset not found")
    if not dataset.get("table_name"):
        raise HTTPException(status_code=400, detail="Dataset is missing table_name")
    if not dataset.get("database_name"):
        raise HTTPException(status_code=400, detail="Dataset database_name is missing")

    datasource = (
        f"{dataset['schema_name']}.{dataset['table_name']}"
        if dataset.get("schema_name")
        else dataset["table_name"]
    )

    hint_fk = fact_key.lower() if fact_key else None
    raw_dims = [
        {"table": dim.get("dimension_table") or dim.get("table_name"),
         "factKey": dim.get("fact_key"), "dimKey": dim.get("join_key")}
        for dim in (dataset.get("dimensions") or [])
    ]
    if hint_fk:
        raw_dims.sort(key=lambda d: 0 if (d.get("factKey") or "").lower() == hint_fk else 1)

    engine_source = _engine_source_for_catalog(dataset.get("database_name") or "")
    db_type = "kaveon" if engine_source else "fabric_sql"
    if db_type != "kaveon":
        try:
            db_type = pool.get_connection_pool(dataset.get("database_name")).db_type
        except Exception:
            pass
    query_result = build_distinct_filter_values_query({
        "datasource": datasource, "column": column,
        "dimensions": raw_dims, "columns": dataset.get("columns") or [],
        "limit": row_limit,
        "filters": narrow_filters,
        "db_type": db_type,
        "engine_source": bool(engine_source),
    })
    if not query_result:
        raise HTTPException(status_code=400, detail="Failed to generate distinct values query")

    sql_text = query_result["sql"]
    key_column = query_result["keyColumn"]
    filtering_tier = query_result["filteringTier"]

    filter_trigger = canonical_source(source or "chart-builder-filter") or "chart-builder-filter"
    tables_used_list = [datasource]
    for dim in (dataset.get("dimensions") or []):
        dt = dim.get("dimension_table") or dim.get("table_name")
        if dt and dt not in tables_used_list:
            tables_used_list.append(dt)

    run_context = json.dumps({
        "source": filter_trigger, "datasetId": int(dataset_id), "column": column,
        "filteringTier": filtering_tier, "database": dataset["database_name"],
        **({} if not chart_id else {"chartId": chart_id}),
        **({} if not dashboard_id else {"dashboardId": dashboard_id}),
    })

    start_time = int(time.time() * 1000)
    try:
        if engine_source:
            result = _execute_engine_read_only(sql_text, engine_source["engine_catalog"], ctx, dataset.get("schema_name"))
            engine_history = _engine_history_fields(result)
            columns, engine_rows = _engine_result_rows(result)
            result = {"columns": columns, "rows": engine_rows, "row_count": len(engine_rows)}
        else:
            result = pool.execute_query(sql_text, dataset["database_name"])
    except HTTPException:
        # Engine admission 429 carries Retry-After and is safe for the client
        # to retry; do not hide it behind this legacy generic execution error.
        raise
    except Exception as e:
        duration_ms = int(time.time() * 1000) - start_time
        try:
            history_svc.create_history({
                "sql_text": sql_text, "duration_ms": duration_ms,
                "row_count": 0, "status": "error", "error_message": str(e),
                "trigger_source": filter_trigger,
                "tables_used": json.dumps(tables_used_list),
                "run_context": run_context, "dataset_id": int(dataset_id),
                "started_at": start_time,
            }, user_id)
        except Exception as history_error:
            logger.warning("query_history_write_failed type=%s", type(history_error).__name__)
        raise HTTPException(status_code=500, detail="Query execution failed")

    duration_ms = int(time.time() * 1000) - start_time
    try:
        history_svc.create_history({
            "sql_text": sql_text, "duration_ms": duration_ms,
            "row_count": len(result.get("rows") or []), "status": "success",
            "trigger_source": filter_trigger,
            "database_name": dataset["database_name"],
            "tables_used": json.dumps(tables_used_list),
            "run_context": run_context, "dataset_id": int(dataset_id),
            "started_at": start_time,
            **(engine_history if engine_source else {}),
        }, user_id)
    except Exception as history_error:
        logger.warning("query_history_write_failed type=%s", type(history_error).__name__)

    rows = result.get("rows_objects") or result.get("rows") or []
    values = []
    for row in rows:
        if isinstance(row, list):
            entry = {"key": row[0], "value": row[1] if len(row) > 1 else row[0]}
        elif isinstance(row, dict):
            entry = {"key": row.get("key", row.get("value")), "value": row.get("value", row.get("key"))}
        else:
            entry = {"key": row, "value": row}
        # The cube answers neither an `IS NOT NULL` nor an `ORDER BY`: a WHERE
        # or an ORDER BY puts the statement back on a full scan, which is the
        # whole thing this path exists to avoid. So the null group is dropped,
        # the order imposed and the page capped here instead. Every other path
        # does all three in SQL, where these are no-ops over an already sorted,
        # already limited, already null-free result.
        if entry["value"] is None:
            continue
        values.append(entry)

    values.sort(key=lambda entry: (entry["value"] is None, str(entry["value"])))
    values = values[:row_limit]

    return {"success": True, "values": values, "keyColumn": key_column, "filteringTier": filtering_tier}


@router.post("/sql/execute")
@statement_route("sql_text")
def execute_sql(data: SqlExecuteBody, response: Response, ctx: UserContext = Depends(require_user_context)):
    # A statement over an Engine catalog is not external execution: the
    # warehouse is gone, the catalog is not. Everything else is a registered
    # data source, resolved from KaveonDB by the pool below -- which is why
    # this no longer refuses what it cannot route to the Engine.
    if _engine_source_for_catalog(data.database):
        return execute_engine_sql(data, response, ctx)
    # Viewers may only execute from dashboard/filter context — not from builder or lab
    _dashboard_sources = {"dashboard-chart", "dashboard-filter", "dataset-filter", "dataset-preview"}
    from middleware.permissions import ROLE_LEVELS
    if ROLE_LEVELS.get(ctx.role, 0) < ROLE_LEVELS["Analyst"]:
        src = (data.source or "").lower()
        if src not in _dashboard_sources:
            from fastapi import HTTPException as _HTTPException
            raise _HTTPException(
                status_code=403,
                detail={"code": "forbidden", "message": "Analyst role required to execute queries."},
            )
        # The dashboard-source exception must not become a write primitive: a Viewer
        # may only run a single read-only SELECT (no INSERT/UPDATE/DELETE/DDL, no
        # stacked statements) even when the request claims a dashboard source.
        assert_read_only(data.sql_text)
    # Never expose Kaveon's current or legacy control-plane tables via Lab/API.
    assert_no_platform_tables(data.sql_text, data.database)
    sql_execute_limiter.check(ctx.email)
    response.headers.update(NO_CACHE)
    user_id = ctx.email

    sql_text = data.sql_text
    database = data.database
    source = data.source
    tables_used = data.tables_used
    chart_id = data.chart_id
    dashboard_id = data.dashboard_id
    chart_type = data.chart_type
    dataset_id = data.dataset_id
    row_limit = data.row_limit
    use_cache = bool(data.use_cache) and not settings.KAVEON_ENTRA_APP_ROLES
    cache_ttl = data.cache_ttl or 300

    trigger_source = canonical_source(source)
    resolved_tables = tables_used or json.dumps(extract_tables_from_sql(sql_text))
    run_context = json.dumps({
        "source": trigger_source, "database": database,
        **({} if chart_id is None else {"chartId": chart_id}),
        **({} if dashboard_id is None else {"dashboardId": dashboard_id}),
        **({} if chart_type is None else {"chartType": chart_type}),
        **({} if dataset_id is None else {"datasetId": int(dataset_id)}),
    })

    # Bound the source result before looking in the cache. The limit is part of
    # the key so a result fetched under a larger limit cannot escape a smaller
    # caller's requested bound.
    hard_limit = min(max(1, int(row_limit)), MAX_RESULT_ROWS) if row_limit else MAX_RESULT_ROWS
    if (chart_type or "").lower() in GEOGRAPHIC_CHART_TYPES:
        hard_limit = min(hard_limit, MAX_GEOGRAPHIC_ROWS)

    # A cached result must not bypass source deactivation, source changes, or
    # caller scoping. Resolve the registered source before every external cache
    # lookup; the secret itself contributes only through a one-way digest.
    source_fingerprint = (
        _registered_source_cache_digest(database, ctx.email, ctx.role)
        if use_cache else ""
    )
    ck = _cache_key(
        database, sql_text, actor=ctx.email, role=ctx.role,
        source_fingerprint=source_fingerprint, row_limit=hard_limit,
    )
    if use_cache:
        cached = _cache_get(ck, cache_ttl)
        if cached is not None:
            row_count = cached.get("row_count") or 0
            cached_truncated = bool(cached.get("truncated"))
            return {
                "columns": cached.get("columns") or [],
                "rows": cached.get("rows") or [],
                # A cached result used to drop `truncated`, so the one surface
                # that reads the cache -- a dashboard tile -- was the one
                # surface that never said its result had been cut.
                "message": (
                    f"Showing the first {row_count:,} rows (cached)" if cached_truncated
                    else f"Returned {row_count} rows (cached)"
                ) if row_count else None,
                "duration_ms": 0,
                "from_cache": True,
                "truncated": cached_truncated,
            }

    start_time = int(time.time() * 1000)
    try:
        result = execute_registered_source(
            sql_text,
            database,
            max_rows=hard_limit,
            actor=ctx.email,
            role=ctx.role,
        )
    except pool.UnknownDataSource:
        # Nothing was attempted: no registered source answers to this name.
        # Saying so beats "Query execution failed", which described a query
        # that never ran.
        raise HTTPException(
            status_code=400,
            detail=f"No active data source named '{database}'. Register it under "
                   "Sources, or name an Engine catalog.",
        ) from None
    except Exception as e:
        duration_ms = int(time.time() * 1000) - start_time
        logger.warning("sql_execute_failed database=%s type=%s", database, type(e).__name__)
        try:
            history_svc.create_history({
                "sql_text": sql_text, "duration_ms": duration_ms,
                "row_count": 0, "status": "error", "error_message": str(e),
                "trigger_source": trigger_source, "tables_used": resolved_tables,
                "run_context": run_context,
                "dataset_id": int(dataset_id) if dataset_id is not None else None,
                "started_at": start_time,
            }, user_id)
        except Exception as he:
            logger.warning("query_history_write_failed type=%s", type(he).__name__)
        raise HTTPException(status_code=500, detail="Query execution failed")

    duration_ms = int(time.time() * 1000) - start_time

    if use_cache:
        _cache_set(ck, {
            "columns": result.get("columns") or [],
            "rows": result.get("rows") or [],
            "row_count": result.get("row_count") or 0,
            "truncated": bool(result.get("truncated")),
        })

    try:
        history_svc.create_history({
            "sql_text": sql_text, "duration_ms": duration_ms,
            "row_count": result.get("row_count") or 0, "status": "success",
            "trigger_source": trigger_source, "tables_used": resolved_tables,
            "run_context": run_context,
            "dataset_id": int(dataset_id) if dataset_id is not None else None,
            "started_at": start_time,
        }, user_id)
    except Exception as e:
        logger.warning("query_history_write_failed type=%s", type(e).__name__)

    row_count = result.get("row_count") or 0
    truncated = bool(result.get("truncated"))
    return {
        "columns": result.get("columns") or [],
        "rows": result.get("rows") or [],
        "message": (f"Showing the first {row_count:,} rows" if truncated else f"Returned {row_count} rows") if row_count else None,
        "duration_ms": duration_ms,
        "from_cache": False,
        "truncated": truncated,
    }


@router.post("/sql/execute-async")
@statement_route("sql_text")
def execute_sql_async(
    data: SqlExecuteBody,
    background_tasks: BackgroundTasks,
    ctx=Depends(require_min_role("Analyst")),
):
    """Start an async query job. Returns job_id immediately for polling."""
    user = ctx.email
    assert_no_platform_tables(data.sql_text, data.database)
    sql_execute_limiter.check(user)
    job_id = str(uuid.uuid4())
    with _ASYNC_JOBS_LOCK:
        _ASYNC_JOBS[job_id] = {
            "status": "running", "owner": user, "cancel_event": threading.Event(),
        }
        # Evict completed jobs older than 10 minutes
        now = time.time()
        stale = [k for k, v in list(_ASYNC_JOBS.items())
                 if v.get("status") != "running" and v.get("finished_at", now) < now - 600]
        for k in stale[:100]:
            _ASYNC_JOBS.pop(k, None)
    background_tasks.add_task(_async_job_run, job_id, data, user, ctx.role)
    return {"job_id": job_id}


@router.get("/sql/async/{job_id}")
def get_async_job(job_id: str, ctx: UserContext = Depends(require_user_context)):
    """Poll the status and result of an async query job."""
    with _ASYNC_JOBS_LOCK:
        job = _ASYNC_JOBS.get(job_id)
        if not ctx.email or not job or job.get("owner") != ctx.email:
            raise HTTPException(status_code=404, detail="Job not found")
        return {
            key: value for key, value in job.items()
            if key not in {"owner", "cancel_event"}
        }


@router.delete("/sql/async/{job_id}")
@allowed_in_demo
def cancel_async_job(job_id: str, ctx: UserContext = Depends(require_user_context)):
    """Signal driver cancellation when supported and discard the owner's job/result."""
    with _ASYNC_JOBS_LOCK:
        job = _ASYNC_JOBS.get(job_id)
        if not ctx.email or not job or job.get("owner") != ctx.email:
            raise HTTPException(status_code=404, detail="Job not found")
        cancel_event = job.get("cancel_event")
        if cancel_event is not None:
            cancel_event.set()
        del _ASYNC_JOBS[job_id]
    return {"ok": True}


@router.delete("/sql/cache")
def invalidate_cache(ctx=Depends(require_min_role("Admin"))):
    """Clear the entire query result cache (admin / manual refresh)."""
    with _QUERY_CACHE_LOCK:
        _QUERY_CACHE.clear()
    return {"ok": True, "cleared": True}


@router.delete("/sql/engine/cancel/{cancel_token}")
def cancel_engine_statement(cancel_token: str,
                            ctx: UserContext = Depends(require_user_context)):
    """Cancel the statement the caller started under *cancel_token*.

    A dashboard chart abandoned mid-flight cannot cancel by query id: it
    never receives the response that carries one. So it names the statement
    up front with a token it minted, and stops it here.

    Idempotent and best effort: a statement that already finished is simply
    not running any more, which is reported as nothing cancelled rather
    than as an error.
    """
    if not re.fullmatch(r"[A-Za-z0-9_-]{8,64}", cancel_token):
        raise HTTPException(status_code=400, detail="Invalid cancellation token")
    from services import engine_bridge
    cancelled = engine_bridge.cancel_tagged(
        _cancel_tag(ctx, cancel_token), ctx.email, ctx.role)
    return {"ok": True, "cancelled": cancelled}


@router.post("/sql/engine")
@statement_route("sql_text")
def execute_engine_sql(data: SqlExecuteBody, response: Response, ctx: UserContext = Depends(require_user_context)):
    """Execute against an active, server-resolved Engine catalog."""
    _assert_engine_execute_permission(data, ctx)
    assert_read_only(data.sql_text)
    assert_no_platform_tables(data.sql_text, data.database)
    sql_execute_limiter.check(ctx.email)
    response.headers.update(NO_CACHE)
    source = _engine_source_for_catalog(data.database)
    if not source:
        raise HTTPException(status_code=404, detail="Active Engine catalog source not found")
    # Authorize the resolved catalog as well as the supplied name. Keep the
    # original role for dataset visibility, caching and history.
    execution_ctx = ctx
    if ctx.role == "Viewer":
        if source["engine_catalog"] not in settings.demo_query_catalogs():
            raise HTTPException(403, "Catalog is outside this demo")
        from dataclasses import replace
        execution_ctx = replace(ctx, role="Analyst")
    # Engine requires a selected schema.  Resolve it from the authorized saved
    # dataset instead of accepting a browser-supplied schema name.
    if data.dataset_id is None:
        raise HTTPException(status_code=400, detail="An Engine chart query requires a dataset")
    dataset = datasets_svc.get_dataset_by_id(str(data.dataset_id), ctx.email, ctx.role)
    if not dataset:
        raise HTTPException(status_code=404, detail="Dataset not found")
    if (dataset.get("database_name") or "").casefold() != source["engine_catalog"].casefold():
        raise HTTPException(status_code=400, detail="Dataset is not bound to the selected Engine catalog")
    schema = dataset.get("schema_name") or None
    if not schema:
        raise HTTPException(status_code=400, detail="Engine dataset is missing schema_name")
    # Keep the same output ceiling in the key as execution. A result cached for
    # one dataset/schema, principal, role, or row bound must not be replayed in
    # another caller's context.
    hard_limit = (min(max(1, int(data.row_limit)), MAX_RESULT_ROWS)
                  if data.row_limit else MAX_RESULT_ROWS)
    if (data.chart_type or "").lower() in GEOGRAPHIC_CHART_TYPES:
        hard_limit = min(hard_limit, MAX_GEOGRAPHIC_ROWS)
    engine_scope = json.dumps(
        [source.get("id"), source["engine_catalog"], data.dataset_id, schema],
        ensure_ascii=False, separators=(",", ":"),
    )
    engine_fingerprint = hashlib.sha256(engine_scope.encode("utf-8")).hexdigest()
    cache_key = _cache_key(
        source["engine_catalog"], data.sql_text,
        actor=ctx.email, role=ctx.role,
        source_fingerprint=engine_fingerprint, row_limit=hard_limit,
    )
    cache_ttl = data.cache_ttl or 300
    if data.use_cache and ctx.role != "Viewer" and not settings.KAVEON_ENTRA_APP_ROLES:
        cached = _cache_get(cache_key, cache_ttl)
        if cached is not None:
            return {
                "columns": cached.get("columns") or [],
                "rows": cached.get("rows") or [],
                "query_id": None,
                "duration_ms": 0,
                "from_cache": True,
                "approx": bool(cached.get("approx")),
                "truncated": bool(cached.get("truncated")),
            }
    started_at = int(time.time() * 1000)
    try:
        result, finished = _execute_engine_chart_statement(
            data.sql_text, source["engine_catalog"], execution_ctx, schema,
            data.cancel_token)
    except HTTPException as error:
        failure = error.detail if isinstance(error.detail, dict) else {}
        try:
            history_svc.create_history({
                "sql_text": data.sql_text,
                "database_name": source["engine_catalog"],
                "duration_ms": int(time.time() * 1000) - started_at,
                "row_count": 0,
                "status": "error",
                "error_message": str(error.detail),
                "trigger_source": canonical_source(data.source or "studio"),
                "dataset_id": str(data.dataset_id),
                "tables_used": data.tables_used or json.dumps(extract_tables_from_sql(data.sql_text)),
                "engine_query_id": failure.get("query_id"),
                **({"engine_details": failure["engine_details"]}
                   if isinstance(failure.get("engine_details"), dict) else {}),
            }, ctx.email)
        except Exception as history_error:
            logger.warning("query_history_write_failed type=%s", type(history_error).__name__)
        if failure:
            raise HTTPException(
                status_code=error.status_code,
                detail=failure.get("message", "Engine query failed"),
                headers=error.headers,
            ) from None
        raise
    columns, rows = _engine_result_rows(result)
    if finished is not None:
        columns, rows = finished
    # The result already came from Engine; bound only what Studio retains and
    # sends to its client, and keep that same bound in the cache key above.
    truncated = len(rows) > hard_limit
    rows = rows[:hard_limit]
    approximate = _engine_approximate(result)
    if data.use_cache and ctx.role != "Viewer" and not settings.KAVEON_ENTRA_APP_ROLES:
        _cache_set(cache_key, {"columns": columns, "rows": rows,
                               "row_count": len(rows), "approx": approximate,
                               "truncated": truncated})
    try:
        history_svc.create_history({
            "sql_text": data.sql_text,
            "database_name": source["engine_catalog"],
            "duration_ms": result.get("elapsed_ms", 0),
            "row_count": len(rows),
            "status": "success",
            "trigger_source": canonical_source(data.source or "studio"),
            "dataset_id": str(data.dataset_id),
            "tables_used": data.tables_used or json.dumps(extract_tables_from_sql(data.sql_text)),
            **_engine_history_fields(result),
        }, ctx.email)
    except Exception as history_error:
        logger.warning("query_history_write_failed type=%s", type(history_error).__name__)
    # `approx` is the Engine's own report that an output came from a sketch.
    # The chart reads it to label the number as an estimate, so it is always
    # present rather than only when it is true.
    return {"columns": columns, "rows": rows,
            "query_id": result.get("id"), "duration_ms": result.get("elapsed_ms", 0),
            "approx": approximate, "truncated": truncated}
