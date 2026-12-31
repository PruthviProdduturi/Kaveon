"""
DLM — Data Language Model (per-dataset compiled context artifact).

A DLM is the *retrievable* compilation of everything Kaveon knows about one
dataset — structure, value inventory, statistics, usage — built so a natural-
language question can be resolved to the right columns/filters **without a
hosted LLM and without a data scan**.

It sits one layer above the context engine:

    context_profiler  ->  context_snapshots   (raw per-element stats, from pg_stats)
    dlm (this module) ->  dlm_artifact         (compiled manifest + rollups per dataset)
                          dlm_value_index       (value -> column/key resolution)
                          dlm_router            (cross-dataset "which dataset?" summaries)

"Generate DLM" is an *encode* step, not a train step: one global compressor
(future v2, RQ-VAE discrete codes) is applied per dataset; v1 uses the
zero-scan statistics the profiler already captured. The v2 code columns
(``codes``) are reserved now so the discrete-code upgrade needs no migration.

Storage: metadata DB (``database.metadata``). Value/stat inputs come from the
context engine, which is Postgres-only — so the value-index/stats portion
degrades to a no-op on other metadata dialects while the manifest still builds.
"""

from __future__ import annotations

import hashlib
from collections import OrderedDict
import json
import logging
import os
import re
import threading
from concurrent.futures import ThreadPoolExecutor
import time as _time_mod
import unicodedata
import uuid
from contextvars import ContextVar
from dataclasses import dataclass, field
from datetime import datetime, timezone
from typing import Any, Dict, List, Optional

import database.metadata as meta
import database.pool as pool
import dlm.profiler as profiler
import dlm.engine_dialect as dialects
import services.datasets as datasets_svc
import dlm.hll as hll
import dlm.curation as auto_curation
from dlm import vocabulary_gaps
import dlm.classes as classes
from services import engine_cube_rewrite
from services import revalidating_cache

logger = logging.getLogger(__name__)

_MAX_COMPILED_INDEX_ROWS = 10_000


@dataclass
class _RetirementBuildState:
    values: List[Dict[str, Any]] = field(default_factory=list)
    answers: List[Dict[str, Any]] = field(default_factory=list)
    sketches: List[Dict[str, Any]] = field(default_factory=list)
    router: Dict[str, Any] = field(default_factory=dict)
    manifest: Dict[str, Any] = field(default_factory=dict)
    curation: Dict[str, Any] = field(default_factory=dict)
    answer_sets: Dict[str, List[Dict[str, Any]]] = field(default_factory=dict)


_RETIREMENT_BUILD: ContextVar[Optional[_RetirementBuildState]] = ContextVar(
    "dlm_retirement_build", default=None,
)


@dataclass
class _RetirementServingState:
    actor: str
    role: str
    artifacts: Dict[str, tuple] = field(default_factory=dict)
    all_loaded: bool = False
    # The dataset, definition and run records this request has already read,
    # and the digest of what they say about compiled content. Held here so one
    # request lists the catalog once, whether the answer comes from the
    # artifacts or from a cache keyed on these records.
    context: object = None
    identity: Optional[str] = None


_RETIREMENT_SERVING: ContextVar[Optional[_RetirementServingState]] = ContextVar(
    "dlm_retirement_serving", default=None,
)


def _with_serving_identity(actor: Optional[str], role: str, invoke):
    """Serve from compiled KaveonDB context under the caller's identity when the
    PostgreSQL-free runtime is requested, the same gate the build state uses.
    Otherwise the legacy DLM tables serve and no serving state is installed:
    a PostgreSQL artifact carries no compiled context, so the serving-state
    branches would read nothing from it and re-enter its own value count."""
    if not actor or _RETIREMENT_SERVING.get() is not None:
        return invoke()
    token = _RETIREMENT_SERVING.set(_RetirementServingState(actor, role))
    try:
        return invoke()
    finally:
        _RETIREMENT_SERVING.reset(token)


def _serving_artifact(dataset_id: str) -> Optional[dict]:
    state = _RETIREMENT_SERVING.get()
    if state is None:
        return None
    dataset_id = str(dataset_id)
    cached = state.artifacts.get(dataset_id)
    if cached is not None:
        return cached[1]
    artifact = get_dlm(dataset_id, state.actor, state.role)
    if artifact is None:
        state.artifacts[dataset_id] = ((0, "missing"), None)
        return None
    identity = (artifact.get("version"), hashlib.sha256(
        json.dumps(artifact, sort_keys=True, separators=(",", ":"), ensure_ascii=False).encode("utf-8")
    ).hexdigest())
    state.artifacts[dataset_id] = (identity, artifact)
    return artifact


# How many compiled artifacts are fetched at once. Enough to cover a normal
# installation in one round of reads, small enough that the request path never
# opens an unreasonable number of connections.
_ARTIFACT_READ_CONCURRENCY = 8


def _read_artifacts(dataset_ids: List[str], context) -> List[object]:
    """Fetch each dataset's compiled artifact, concurrently.

    Returns one entry per id, in order: the artifact, None when the dataset
    has none, or the exception raised trying to read it — so one failure is
    reported against its own dataset rather than losing the whole batch.
    """
    state = _RETIREMENT_SERVING.get()
    if state is None or not dataset_ids:
        return []
    if len(dataset_ids) == 1:
        try:
            return [get_dlm(dataset_ids[0], state.actor, state.role, context=context)]
        except Exception as error:  # noqa: BLE001 - reported per dataset
            return [error]

    def _read(dataset_id: str):
        # The identity is passed explicitly rather than read from the context
        # variable, which a worker thread does not inherit.
        try:
            return get_dlm(dataset_id, state.actor, state.role, context=context)
        except Exception as error:  # noqa: BLE001 - reported per dataset
            return error

    workers = min(_ARTIFACT_READ_CONCURRENCY, len(dataset_ids))
    with ThreadPoolExecutor(max_workers=workers,
                            thread_name_prefix="dlm-artifact") as pool:
        return list(pool.map(_read, dataset_ids))


def _loaded_identity() -> Optional[str]:
    """List the catalog once for this request and digest what it says.

    The listings are what establish whether anything compiled has changed, and
    they cost a fraction of fetching the artifacts they point at — so they are
    taken first, and their digest decides whether the artifacts are needed at
    all. A caller that cannot list gets no key, and is answered the slow,
    always-correct way.
    """
    state = _RETIREMENT_SERVING.get()
    if state is None:
        return None
    if state.identity is None and state.context is None:
        from services import dlm_compiled_artifact
        try:
            state.context = dlm_compiled_artifact.load_bulk_context(state.actor)
            state.identity = dlm_compiled_artifact.context_identity(state.context)
        except Exception:
            logger.exception("compiled context listing failed for %s", state.actor)
            state.context, state.identity = None, None
    return state.identity


def _serving_artifacts() -> List[dict]:
    state = _RETIREMENT_SERVING.get()
    if state is None:
        return []
    if not state.all_loaded:
        from services import dlm_compiled_artifact
        # One read of the datasets, definitions and runs for the whole page.
        #
        # This resolved each artifact independently, and resolving one lists
        # every DLM run and reads its dataset — so the cost was a full run
        # listing and a dataset read per dataset. The banner above the composer
        # took twenty-five seconds to draw, and got slower as more datasets
        # gained context, because succeeding is what made it fetch anything.
        #
        # The PostgreSQL path this replaced read every artifact in a single
        # query. Restoring that shape is the point: three listings, then the
        # artifact content, which genuinely is per dataset.
        try:
            # Reuses the listing this request may already have taken to decide
            # whether it needed the artifacts at all.
            _loaded_identity()
            context = state.context
            if context is None:
                context = dlm_compiled_artifact.load_bulk_context(state.actor)
            dataset_ids = list(context.datasets)
        except Exception:
            # A caller that cannot list in bulk still gets the page, one read
            # at a time, rather than no page at all.
            context, dataset_ids = None, [
                str(record.get("id") or "")
                for record in __import__("services.product_store", fromlist=["x"])
                .list_records("dataset", state.actor, "Admin", max_records=1000)
            ]
        pending = [dataset_id for dataset_id in dataset_ids
                   if dataset_id and dataset_id not in state.artifacts]
        # Each artifact is one object fetched from storage and verified against
        # the digest its run recorded. They are independent reads, and done one
        # after another the page waited for all of them in turn — the reads
        # themselves are a fraction of the wall time they cost.
        #
        # Bounded, because this is the request path: a page with many compiled
        # datasets should not open an unbounded number of connections at once.
        for dataset_id, artifact in zip(pending, _read_artifacts(pending, context)):
            if isinstance(artifact, BaseException):
                # One unreadable artifact is not the page. It is recorded as
                # absent, exactly as a dataset with no compiled context is, and
                # the reason goes to the log rather than to the reader.
                logger.exception("compiled context unreadable for dataset %s",
                                 dataset_id, exc_info=artifact)
                state.artifacts[dataset_id] = ((0, "missing"), None)
                continue
            if artifact is None:
                state.artifacts[dataset_id] = ((0, "missing"), None)
                continue
            identity = (artifact.get("version"), hashlib.sha256(
                json.dumps(artifact, sort_keys=True, separators=(",", ":"),
                           ensure_ascii=False).encode("utf-8")
            ).hexdigest())
            state.artifacts[dataset_id] = (identity, artifact)
        state.all_loaded = True
    return [entry[1] for entry in state.artifacts.values() if entry[1] is not None]


def _dataset_by_id(dataset_id: str):
    state = _RETIREMENT_SERVING.get()
    if state is not None:
        return datasets_svc.get_dataset_by_id(str(dataset_id), state.actor, state.role)
    return datasets_svc.get_dataset_by_id(str(dataset_id))

# Low-cardinality dimensions get a value index; high-card columns (ids, free
# text) are matched structurally, never by value.
_MAX_CARDINALITY_FOR_VALUES = 1000

# Common aliases so "USA"/"America" resolve to "United States", etc. Keyed and
# valued by normalized (lowercased) text.
_VALUE_ALIASES = {
    "usa": "united states", "us": "united states", "u s": "united states",
    "america": "united states", "united states of america": "united states",
    "uk": "united kingdom", "u k": "united kingdom", "britain": "united kingdom",
    "great britain": "united kingdom", "uae": "united arab emirates",
    "south korea": "korea", "s korea": "korea", "russia": "russian federation",
}

# Words that never denote a filter value on their own — prevents "in" matching
# "India", "for" matching a value, etc.
_STOPWORDS = frozenset({
    "in", "by", "for", "of", "the", "to", "a", "an", "and", "or", "per", "top",
    "show", "get", "what", "how", "is", "are", "was", "over", "time", "trend",
    "total", "all", "each", "across", "vs", "versus", "with", "on", "at", "from",
    "me", "give", "list", "average", "avg", "sum", "count", "number", "share",
})

# Generic quantifier words that must not sway metric matching. They appear in
# metric names ("Total Queries") and questions ("total number of users") alike,
# so counting them makes "users" tie with "total" and the wrong metric win.
#
# Declared here, above the router, because routing discounts exactly the same
# words — see `_ROUTE_NOISE`.
_GENERIC_METRIC_TOKENS = {"sum", "avg", "average", "mean", "count", "total",
                         "number", "num", "amount", "overall", "all", "of", "the"}

# Seed synonym lexicon — column/metric aliases that let "revenue"/"sales"/"top
# line" hit the same element with no model. Admin-editable overrides land in the
# manifest later; this is the cold-start floor.
_SEED_SYNONYMS: Dict[str, List[str]] = {
    # finance / business
    "revenue":      ["sales", "turnover", "top line", "income", "sell", "sold", "selling", "earned"],
    "cost":         ["spend", "expense", "expenditure", "pricing", "price", "cheap", "expensive", "paid"],
    "profit":       ["margin", "earnings", "net income", "bottom line", "gain", "surplus"],
    "loss":         ["deficit", "shortfall", "negative"],
    "budget":       ["allocation", "funding", "appropriation"],
    "transaction":  ["order", "purchase", "deal", "payment", "checkout"],
    "export":       ["exports", "exported", "outbound", "shipment"],
    "import":       ["imports", "imported", "inbound"],
    "gdp":          ["gross domestic product", "output", "economic output"],
    # counts / quantities
    "count":        ["number", "total", "volume", "qty", "quantity", "how many", "tally"],
    "rate":         ["ratio", "percentage", "pct", "percent", "fraction", "share", "proportion"],
    "average":      ["avg", "mean", "typical", "per capita"],
    "maximum":      ["max", "highest", "peak", "top", "most", "largest", "biggest", "greatest"],
    "minimum":      ["min", "lowest", "bottom", "least", "smallest", "fewest"],
    # people / users
    "customer":     ["client", "account", "user", "buyer", "subscriber", "member", "person"],
    "employee":     ["staff", "worker", "headcount", "hc", "fte", "personnel", "team member"],
    "population":   ["people", "inhabitants", "residents", "citizens"],
    # health / epidemiology
    "deaths":       ["mortality", "fatality", "fatalities", "died", "killed", "deceased"],
    "cases":        ["infections", "infected", "positive", "confirmed", "diagnosed"],
    "vaccination":  ["vaccine", "vaccinated", "immunization", "jab", "dose", "inoculation"],
    "hospitalization": ["admitted", "hospital", "icu", "inpatient"],
    "recovery":     ["recovered", "healed", "cured", "discharged"],
    # energy / climate
    "emission":     ["emissions", "co2", "carbon", "ghg", "greenhouse", "pollution"],
    "generation":   ["produced", "output", "supply", "capacity"],
    "consumption":  ["usage", "demand", "consumed", "utilized", "utilization"],
    "renewable":    ["solar", "wind", "hydro", "clean", "green"],
    "fossil":       ["coal", "oil", "gas", "petroleum", "nonrenewable"],
    "temperature":  ["temp", "warming", "heat", "degrees"],
    # product / tech
    "provider":     ["vendor", "supplier", "publisher", "maker", "manufacturer"],
    "model":        ["variant", "version", "sku", "product"],
    "plan":         ["tier", "segment", "segments", "subscription", "package", "license"],
    "score":        ["rating", "grade", "benchmark", "performance", "rank"],
    "accuracy":     ["precision", "quality", "correctness", "fidelity"],
    "latency":      ["response time", "delay", "lag", "speed"],
    "event":        ["action", "activity", "occurrence", "log", "record", "entry"],
    "session":      ["visit", "pageview", "interaction", "engagement"],
    "churn":        ["attrition", "turnover", "cancellation", "lost"],
    "retention":    ["kept", "renewed", "sticky", "loyalty"],
    "acquisition":  ["signup", "registration", "onboarding", "new user", "conversion"],
    "active":       ["engaged", "dau", "mau", "wau", "live"],
    # geography / dimensions
    "region":       ["geography", "geo", "area", "territory", "zone", "continent"],
    "country":      ["nation", "state", "sovereign"],
    "city":         ["town", "municipality", "metro", "urban"],
    "industry":     ["sector", "vertical", "field", "domain"],
    "category":     ["type", "class", "group", "kind", "classification"],
    "channel":      ["source", "medium", "origin", "referral", "touchpoint"],
    # time
    "date":         ["day", "time", "period", "when", "timestamp"],
    "year":         ["annual", "yearly", "yr"],
    "month":        ["monthly", "mo"],
    "quarter":      ["quarterly", "qtr", "q1", "q2", "q3", "q4"],
    "week":         ["weekly", "wk"],
    # transport
    "trip":         ["ride", "journey", "fare", "travel", "commute"],
    "distance":     ["miles", "km", "kilometers", "length", "mileage"],
    "duration":     ["time", "minutes", "hours", "elapsed"],
    "passenger":    ["rider", "traveler", "occupant"],
    "fare":         ["charge", "fee", "toll", "cost"],
}


def _now_iso() -> str:
    return datetime.now(timezone.utc).replace(tzinfo=None).isoformat()


# --------------------------------------------------------------------------- #
# self-migrating storage                                                       #
# --------------------------------------------------------------------------- #

_DDL = """
CREATE TABLE IF NOT EXISTS dlm_artifact (
    dataset_id     TEXT PRIMARY KEY,
    version        INTEGER NOT NULL DEFAULT 1,
    manifest       TEXT NOT NULL,          -- JSON: columns, join graph, grain, metrics, synonyms
    stats_rollup   TEXT,                   -- JSON: row_count, cardinalities, freshness
    usage_rollup   TEXT,                   -- JSON: per-table usage from query_history
    embeds         TEXT,                   -- v1 (reserved): packed dense element vectors
    codes          TEXT,                   -- v2 (reserved): RQ-VAE discrete codes
    curation       TEXT,                   -- JSON: per-dataset human overrides (aliases, breakdowns, additivity...)
    source_hash    TEXT NOT NULL,          -- schema+snapshot fingerprint for change-detection
    built_at       TEXT NOT NULL,
    status         TEXT NOT NULL DEFAULT 'ready'   -- building | ready | stale | error | unsupported
);
ALTER TABLE dlm_artifact ADD COLUMN IF NOT EXISTS curation TEXT;

CREATE TABLE IF NOT EXISTS dlm_value_index (
    id            TEXT PRIMARY KEY,
    dataset_id    TEXT NOT NULL,
    element_key   TEXT NOT NULL,           -- schema.table.column
    value_text    TEXT NOT NULL,           -- the distinct value as stored
    value_norm    TEXT NOT NULL,           -- lowercased/trimmed/deaccented for match
    key_column    TEXT,                    -- surrogate key column if role-playing dim
    key_value     TEXT,                    -- the key to filter on
    freq          DOUBLE PRECISION DEFAULT 0,   -- approx row support
    source        TEXT                     -- 'pg_stats.most_common_vals' etc.
);
CREATE INDEX IF NOT EXISTS idx_dlm_value_norm ON dlm_value_index (dataset_id, value_norm);
CREATE INDEX IF NOT EXISTS idx_dlm_value_elem ON dlm_value_index (element_key);
CREATE UNIQUE INDEX IF NOT EXISTS ux_dlm_value_uniq
    ON dlm_value_index (dataset_id, element_key, value_norm);

CREATE TABLE IF NOT EXISTS dlm_router (
    dataset_id   TEXT PRIMARY KEY,
    summary      TEXT NOT NULL,            -- what this dataset is about
    terms        TEXT,                     -- JSON: normalized keyword bag for lexical routing
    embeds       TEXT,                     -- v1 (reserved)
    codes        TEXT,                     -- v2 (reserved): same code space as artifacts
    updated_at   TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS dlm_answers (
    id           TEXT PRIMARY KEY,
    dataset_id   TEXT NOT NULL,
    metric_name  TEXT NOT NULL,
    group_col    TEXT NOT NULL DEFAULT '',  -- '' = grand total (no group-by)
    columns      TEXT NOT NULL,             -- JSON: [column names]
    rows         TEXT NOT NULL,             -- JSON: precomputed result rows
    computed_at  TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS ux_dlm_answers
    ON dlm_answers (dataset_id, metric_name, group_col);

CREATE TABLE IF NOT EXISTS dlm_sketch (
    id           TEXT PRIMARY KEY,
    dataset_id   TEXT NOT NULL,
    metric_name  TEXT NOT NULL,             -- the non-additive COUNT(DISTINCT) metric
    dims         TEXT NOT NULL,              -- JSON: cuboid dim columns (canonical order)
    cell_key     TEXT NOT NULL,             -- JSON array of values per dim (empty string = header row)
    registers    TEXT NOT NULL,             -- sparse JSON registers (header row carries p + dims)
    computed_at  TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_dlm_sketch ON dlm_sketch (dataset_id, metric_name);
"""

_tables_ready = False


def ensure_tables() -> None:
    global _tables_ready
    if _RETIREMENT_BUILD.get() is not None or _RETIREMENT_SERVING.get() is not None:
        return
    if _tables_ready:
        return
    for stmt in filter(str.strip, _DDL.split(";")):
        meta.execute(stmt)
    _tables_ready = True


# --------------------------------------------------------------------------- #
# public: generate / read a DLM                                                #
# --------------------------------------------------------------------------- #


def generate_dlm(dataset_id: str, force: bool = False, actor: Optional[str] = None,
                 role: str = "Viewer") -> Dict[str, Any]:
    state = _RetirementBuildState()
    token = _RETIREMENT_BUILD.set(state)
    try:
        return _generate_dlm_impl(dataset_id, force, actor, role)
    finally:
        _RETIREMENT_BUILD.reset(token)


def _generate_dlm_impl(dataset_id: str, force: bool = False,
                       actor: Optional[str] = None,
                       role: str = "Viewer") -> Dict[str, Any]:
    """Compile (or refresh) the DLM artifact for one dataset. Idempotent: a
    matching ``source_hash`` short-circuits unless *force*. Returns a summary."""
    import time as _time
    _gen_t0 = _time.time()
    ensure_tables()

    ds = datasets_svc.get_dataset_by_id(str(dataset_id))
    if not ds:
        return {"ok": False, "reason": "dataset_not_found", "dataset_id": dataset_id}

    state = _RETIREMENT_BUILD.get()
    prior_artifact = None
    if state is not None:
        if not actor:
            raise RuntimeError("Retirement DLM generation requires actor identity")
        # None when nothing is compiled yet, or when the artifact predates the
        # dataset's current revision. Either way there is no prior curation to
        # carry forward, and compiling is exactly what is being asked for.
        prior_artifact = get_dlm(str(dataset_id), actor, "Admin")
        prior_context = prior_artifact.get("compiled_context") if prior_artifact else None
        if isinstance(prior_context, dict) and isinstance(prior_context.get("curation"), dict):
            state.curation = dict(prior_context["curation"])

    database = ds.get("database_name") or _metadata_database()
    schema = ds.get("schema_name") or "public"
    columns = ds.get("columns") or []
    dimensions = ds.get("dimensions") or []
    metrics = ds.get("metrics") or []

    # An Engine-backed dataset compiles from the Engine's table definition:
    # the declared shape is what its questions are answered from (the cube),
    # and the source version observed now is what the artifact reflects.
    binding = _engine_binding(ds)
    engine_table: Optional[Dict[str, Any]] = None
    engine_version: Optional[Dict[str, Any]] = None
    if binding:
        from services import engine_datasets
        engine_table = engine_datasets.resolve_table(binding["table_id"], _SERVICE_ACTOR, "Admin")
        engine_version = _engine_version(binding["table_id"])
        columns = _with_engine_column_types(ds, columns)
    hint_token = _BOUND_ENGINE_CATALOG.set(binding["catalog"] if binding else None)
    try:
        return _generate_dlm_bound(dataset_id, force, actor, ds, state, prior_artifact, database, schema,
                                   columns, dimensions, metrics, binding, engine_table, engine_version,
                                   _gen_t0, role)
    finally:
        _BOUND_ENGINE_CATALOG.reset(hint_token)


def _generate_dlm_bound(dataset_id: str, force: bool, actor: Optional[str], ds: dict, state,
                        prior_artifact: Optional[dict], database: str, schema: str, columns: List[dict],
                        dimensions: List[dict], metrics: List[dict], binding: Optional[dict],
                        engine_table: Optional[dict], engine_version: Optional[dict],
                        _gen_t0: float, role: str = "Viewer") -> Dict[str, Any]:
    import time as _time
    shape = (engine_table or {}).get("shape") if binding else None

    # What the Engine knows about this table — the substrate auto-curation
    # derives the context spec from. Metadata reads only; None when the table
    # has no statistics record, which degrades the spec to the old heuristic.
    facts = _engine_facts(binding, columns, shape)
    derived_spec = _suggest_spec(columns, metrics, shape=shape, engine=bool(binding), facts=facts)

    # 1) fingerprint the structural definition — cheap change-detection
    source_hash = _fingerprint(ds, columns, dimensions, metrics, shape)
    if not force:
        if state is not None:
            existing = prior_artifact
        else:
            existing = meta.query_one(
                "SELECT source_hash, status FROM dlm_artifact WHERE dataset_id = @param0",
                [str(dataset_id)],
            )
        if existing and existing.get("source_hash") == source_hash and existing.get("status") == "ready":
            return {"ok": True, "dataset_id": dataset_id, "status": "ready", "rebuilt": False}

    # 2) refresh the zero-scan statistics substrate (no-op off Postgres).
    #    ANALYZE first so pg_stats is complete for freshly-loaded tables.
    stats_supported = False
    try:
        _analyze_tables(database, schema, _dataset_tables(columns, dimensions,
                        ds.get("table_name") or ds.get("fact_table")))
        if _RETIREMENT_BUILD.get() is None:
            prof = profiler.build_context(database, schema)
            stats_supported = bool(prof.get("supported"))
    except Exception:
        stats_supported = False

    # Without catalog statistics a rebuild can only be an improvement if the
    # caller asked for one: a background sweep keeps a ready artifact rather
    # than replacing it with less, but an explicit force always rebuilds —
    # native catalogs never have a profiler, so this is their only path. An
    # Engine-backed dataset is rebuilt whenever asked: its value index comes
    # from the cube in a handful of context answers, and the freshness sweep
    # only asks when the table's source version moved.
    if not stats_supported and not force and not binding:
        existing_art = (prior_artifact if state is not None
                        else meta.query_one(
                            "SELECT status FROM dlm_artifact WHERE dataset_id = @param0",
                            [str(dataset_id)],
                        ))
        if existing_art and existing_art.get("status") == "ready":
            logger.info("Profiler unavailable for dataset %s — preserving existing ready artifact", dataset_id)
            return {"ok": True, "dataset_id": dataset_id, "status": "ready",
                    "rebuilt": False, "reason": "profiler_unavailable_preserved_existing"}

    snapshots = {}
    if stats_supported:
        try:
            snapshots = profiler.load_snapshots(database)
        except Exception:
            snapshots = {}

    # 3) value inventory — prefer pg_stats most_common_vals (zero scan); fall
    #    back to a bounded generate-time scan for views / unanalyzed tables that
    #    have no catalog stats. Only low-cardinality dimensions get indexed.
    cube_dims = {str(d.get("name")) for d in ((shape or {}).get("dimensions") or []) if d.get("name")}
    indexable = set(auto_curation.indexable_dimensions(derived_spec)) if facts and facts.known() else None
    value_rows = _value_inventory(str(dataset_id), database, schema, columns, dimensions,
                                  snapshots, stats_supported, cube_dims=cube_dims,
                                  indexable=indexable)

    # 4) usage rollup — how often each table has actually been asked about
    usage_rollup = _usage_rollup(schema, columns, dimensions, snapshots)

    # 5) stats rollup — cardinalities / row counts / freshness / date-range digest
    stats_rollup = _stats_rollup(database, schema, columns, dimensions, snapshots, metrics,
                                 ds.get("date_column"), ds.get("table_name") or ds.get("fact_table"))
    if not (stats_rollup.get("row_counts") or {}):
        native_counts = _native_row_counts(
            database,
            schema,
            _dataset_tables(columns, dimensions,
                            ds.get("table_name") or ds.get("fact_table")),
        )
        stats_rollup["row_counts"] = native_counts
        if native_counts:
            stats_rollup["row_count_source"] = "kaveon_engine_exact"
    if binding:
        # What an Engine-backed answer reflects: the table, its declared shape
        # and the source version the artifact was compiled against.
        stats_rollup["engine"] = {
            "table_id": binding["table_id"],
            "table": f"{binding['catalog']}.{binding['schema']}.{binding['table']}",
            "shape": shape,
            "source_version": (engine_version or {}).get("source_version"),
            "observed_at_ms": (engine_version or {}).get("observed_at_ms"),
        }
    else:
        stats_rollup["change_counter"] = _change_counter(
            database, schema, ds.get("table_name") or ds.get("fact_table"))

    # 6) manifest — the deterministic assembler's map of the dataset
    manifest = _manifest(ds, columns, dimensions, metrics, shape=shape, engine=bool(binding),
                         facts=facts, spec=derived_spec)

    # 7) persist artifact + value index + router summary atomically-ish
    _persist_value_index(str(dataset_id), value_rows)
    _upsert_artifact(str(dataset_id), manifest, stats_rollup, usage_rollup,
                     source_hash, "building" if stats_supported else "unsupported")
    _upsert_router(str(dataset_id), ds, columns, metrics, value_rows)

    # refresh the cached effective spec so precompute (and serving) see the freshly
    # written suggestions overlaid with any persisted human curation.
    _SPEC_CACHE.pop(str(dataset_id), None)
    spec = _effective_spec(str(dataset_id))

    # 8) precompute the common answers (each metric's total + per-dimension
    #    breakdown the spec marks for precompute) so those questions serve from
    #    context with no live query. A handful of scans now; a lookup forever after.
    precompute_report: Dict[str, Any] = {}
    if binding:
        # The Engine's cube is this dataset's answer-from-context: no cells
        # are copied into the warehouse's answer tables.
        answers = 0
        if _RETIREMENT_BUILD.get() is None:
            meta.execute("DELETE FROM dlm_answers WHERE dataset_id = @param0", [str(dataset_id)])
            meta.execute("DELETE FROM dlm_sketch WHERE dataset_id = @param0", [str(dataset_id)])
        precompute_report["context"] = "engine cube" if shape else "none (no declared shape)"
    else:
        answers = _precompute_answers(str(dataset_id), database, schema,
                                      ds.get("table_name") or ds.get("fact_table"),
                                      columns, dimensions, metrics, spec, report=precompute_report,
                                      date_column=ds.get("date_column"))
    _evict_answers(str(dataset_id))  # invalidate in-memory caches after regen
    _SKETCH_CACHE.pop(str(dataset_id), None)
    _RANGE_CACHE.pop(str(dataset_id), None)
    _STATS_CACHE.pop(str(dataset_id), None)
    artifact_status = "ready" if stats_supported or answers > 0 or value_rows or binding else "unsupported"
    # record generation timing (+ what drove it) into the stored stats rollup so
    # the dataset page can be transparent about how long it took and why.
    duration_ms = int((_time.time() - _gen_t0) * 1000)
    stats_rollup["generation"] = {
        "duration_ms": duration_ms,
        "built_at": _now_iso(),
        "answers_precomputed": answers,
        "values_indexed": len(value_rows),
        "rows_scanned": max((stats_rollup.get("row_counts") or {}).values(), default=None),
        "scans": 1 + len([c for c in columns if c.get("is_dimension")]) + (1 if ds.get("date_column") else 0),  # totals + per-dim + days
        "skipped_breakdowns": precompute_report.get("skipped") or [],
    }
    # 9) dashboard-level curation — precompute N-dim combos for any dashboards
    #    that reference this dataset, so multi-filter interactions serve instantly.
    dash_answers = 0
    if not binding:
        try:
            dash_answers = _curate_linked_dashboards(str(dataset_id), actor)
            if dash_answers:
                answers += dash_answers
                _evict_answers(str(dataset_id))
        except Exception:
            if _RETIREMENT_BUILD.get() is not None:
                raise

    # 10) watermark — track row count + max date for incremental refresh
    row_count = max((stats_rollup.get("row_counts") or {}).values(), default=0)
    max_date = None
    date_col = ds.get("date_column")
    fact_tbl = ds.get("table_name") or ds.get("fact_table")
    if date_col and database and fact_tbl:
        try:
            tbl = f"{_qid(schema)}.{_qid(fact_tbl)}" if schema else _qid(fact_tbl)
            dr = _execute_dataset_query(
                f"SELECT MAX({_qid(date_col)}) AS mx FROM {tbl}", database)
            drow = (dr.get("rows") or dr.get("rows_objects") or [{}])[0]
            max_date = str(drow.get("mx") if isinstance(drow, dict) else drow[0])
        except Exception:
            pass
    stats_rollup["watermark"] = {
        "row_count": int(row_count) if row_count else 0,
        "max_date": max_date,
        "built_at": _now_iso(),
        "method": "full_rebuild",
        **({"source_version": (engine_version or {}).get("source_version")} if binding else {}),
    }

    if artifact_status == "ready":
        publication_actor = actor or str(ds.get("modified_by") or ds.get("created_by") or "")
        from services import dlm_generation_cutover
        state = _RETIREMENT_BUILD.get()
        if state is None:
            raise RuntimeError("Retirement DLM build state is missing")
        dlm_generation_cutover.publish({
            "dataset_id": str(dataset_id), "manifest": manifest,
            "stats_rollup": stats_rollup, "usage_rollup": usage_rollup,
            "source_hash": source_hash, "built_at": _now_iso(),
            "status": "ready", "values_indexed": len(value_rows),
            "compiled_context": {"values": state.values, "answers": state.answers,
                "sketches": state.sketches, "router": state.router,
                "curation": state.curation},
        }, publication_actor, role)
        # A write this process performed does not wait to be rediscovered. The
        # banner is served from memory against a bounded staleness window, and
        # that window exists for writes by *other* processes — context the user
        # has just had generated must be on their next load, whether the caller
        # was the Studio action, the
        # data-change webhook or the freshness sweep (all of which arrive here).
        _COVERAGE_CACHE.invalidate()

    return {
        "ok": True,
        "dataset_id": dataset_id,
        "status": artifact_status,
        "rebuilt": True,
        "stats_supported": stats_supported,
        "columns": len(columns),
        "values_indexed": len(value_rows),
        "answers_precomputed": answers,
        "dashboard_answers": dash_answers,
        "built_at": _now_iso(),
        "method": "manifest + pg_stats value inventory + query_history usage (no LLM, no data scan)",
    }


def _failure_reason(exc: BaseException) -> str:
    """One line a person can act on: the HTTP detail for bridge errors, else the
    exception's own message, never a traceback."""
    detail = getattr(exc, "detail", None)
    if isinstance(detail, dict):
        detail = detail.get("message") or json.dumps(detail, default=str)
    text = str(detail or exc or type(exc).__name__)
    return text[:300]


def _precompute_answers(dataset_id: str, database: str, schema: str, fact: Optional[str],
                        columns: List[dict], dimensions: List[dict], metrics: List[dict],
                        spec: Optional[dict] = None, report: Optional[dict] = None,
                        date_column: Optional[str] = None) -> int:
    """Compute + store the common answers for this dataset: every metric's grand
    total (one scan for all metrics) and every metric grouped by each dimension the
    curated spec marks for precompute, to its configured depth. Stored in dlm_answers
    for instant, no-DB-trip serving. Returns how many answers were stored. Anything
    the source could not deliver is appended to `report["skipped"]` with its
    reason, so a missing breakdown is visible on the dataset page instead of
    silently sending every question live."""
    import database.pool as pool
    skipped: List[Dict[str, str]] = []
    if report is not None:
        report["skipped"] = skipped
    if _RETIREMENT_BUILD.get() is None:
        meta.execute("DELETE FROM dlm_answers WHERE dataset_id = @param0", [dataset_id])
    if not fact or not metrics:
        return 0

    tbl = f"{_qid(schema)}.{_qid(fact)}" if schema else _qid(fact)
    # metric_name -> (alias, expression); alias is a safe positional handle
    mdefs = []
    for i, m in enumerate(metrics):
        name = m.get("name") or m.get("metric_name")
        expr = m.get("expression")
        if name and expr:
            mdefs.append((f"m{i}", name, expr))
    if not mdefs:
        return 0
    now = _now_iso()
    stored = 0

    # 1) grand totals — one scan computes all metrics at once
    sel = ", ".join(f"{expr} AS {alias}" for alias, _n, expr in mdefs)
    try:
        res = _execute_dataset_query(f"SELECT {sel} FROM {tbl}", database)
        row = (res.get("rows") or res.get("rows_objects") or [None])[0]
        vals = list(row.values()) if isinstance(row, dict) else (list(row) if row else [])
        for j, (_a, name, _e) in enumerate(mdefs):
            v = vals[j] if j < len(vals) else None
            _store_answer(dataset_id, name, "", [name], [[_json_scalar(v)]], now)
            stored += 1
    except Exception as exc:
        skipped.append({"dimension": "", "reason": _failure_reason(exc)})
        logger.warning("DLM precompute: grand totals skipped for dataset %s: %s", dataset_id, _failure_reason(exc))

    # 2) per dimension — one scan per dim computes all metrics grouped. Honor the
    #    curated spec: skip dims marked precompute=false/hidden; use the curated depth.
    dspec = (spec or {}).get("dimensions") or {}
    dim_cols = [(_c.get("column_name") or _c.get("name") or "").strip()
                for _c in columns if _c.get("is_dimension")]
    card: Dict[str, int] = {}   # per-dim breakdown row count — drives low-card pair selection
    for dim in dim_cols:
        if not dim:
            continue
        cfg = dspec.get(dim) or {}
        if cfg.get("precompute") is False or cfg.get("hidden"):
            continue
        depth = int(cfg.get("top_n") or 500)
        gsel = ", ".join(f"{expr} AS {alias}" for alias, _n, expr in mdefs)
        # order by the first metric desc so top-N questions can slice the head
        order = mdefs[0][0]
        try:
            res = _execute_dataset_query(
                f"SELECT {_qid(dim)} AS grp, {gsel} FROM {tbl} "
                f"WHERE {_qid(dim)} IS NOT NULL GROUP BY {_qid(dim)} "
                f"ORDER BY {order} DESC LIMIT {int(depth)}", database)
            rows = res.get("rows") or res.get("rows_objects") or []
            if not rows:
                continue
            norm = [(_row_vals(r)) for r in rows]   # [grp, m0, m1, ...]
            card[dim] = len(norm)
            for j, (_a, name, _e) in enumerate(mdefs):
                out = [[_json_scalar(rv[0]), _json_scalar(rv[j + 1] if j + 1 < len(rv) else None)] for rv in norm]
                _store_answer(dataset_id, name, dim, [dim, name], out, now)
                stored += 1
        except Exception as exc:
            skipped.append({"dimension": dim, "reason": _failure_reason(exc)})
            logger.warning("DLM precompute: breakdown by %s skipped for dataset %s: %s", dim, dataset_id, _failure_reason(exc))
            continue

    # 2b) the date column, one cell per day — the time axis of every additive
    #     metric. Year and relative-time windows sum a range of cells, "by month"
    #     rolls cells up, and the day count makes the column a dimension the
    #     cuboid cover can pair with the low-card dims, so "in 2026 by country"
    #     is a context answer too. Non-additive metrics keep their live path.
    rollup_defs = [(alias, name, expr) for alias, name, expr in mdefs
                   if _metric_agg_type(expr) in ("additive", "semi_additive")]
    if date_column and rollup_defs and date_column not in card:
        gsel = ", ".join(f"{expr} AS {alias}" for alias, _n, expr in rollup_defs)
        try:
            res = _execute_dataset_query(
                f"SELECT {_qid(date_column)} AS grp, {gsel} FROM {tbl} "
                f"WHERE {_qid(date_column)} IS NOT NULL GROUP BY {_qid(date_column)} "
                f"ORDER BY grp LIMIT {_DAY_CELL_CAP + 1}", database)
            rows = [_row_vals(r) for r in (res.get("rows") or res.get("rows_objects") or [])]
            if 0 < len(rows) <= _DAY_CELL_CAP:
                card[date_column] = len(rows)
                for j, (_a, name, _e) in enumerate(rollup_defs):
                    out = [[_json_scalar(rv[0]), _json_scalar(rv[j + 1] if j + 1 < len(rv) else None)] for rv in rows]
                    _store_answer(dataset_id, name, date_column, [date_column, name], out, now)
                    stored += 1
        except Exception as exc:
            skipped.append({"dimension": date_column, "reason": _failure_reason(exc)})
            logger.warning("DLM precompute: day cells skipped for dataset %s: %s", dataset_id, _failure_reason(exc))

    # 3) common 2-dim combos — so a two-filter question ("... in Asia Enterprise")
    #    or a two-way breakdown ("by country and industry") serves from context
    #    instead of a live scan. Bounded to low-card pairs (both dims fully
    #    enumerated, cell product under a cap) and a fixed scan budget, so
    #    generation time + storage stay sane.
    #
    #    The budget is spent on cuboids first: one GROUP BY over a few low-card
    #    dims at once yields every pair among them by exact roll-up (SUM/COUNT
    #    add, MIN/MAX nest), so one scan covers up to six pairs instead of one.
    #    Non-additive metrics (COUNT DISTINCT, AVG) cannot be rolled up and keep
    #    the direct per-pair scans below, computed independently per cell.
    CELL_CAP, MAX_PAIRS, HIGH_CARD = 5000, 12, 500
    lowcard = [d for d in card if 0 < card[d] < HIGH_CARD]
    covered: set = set()
    budget = MAX_PAIRS
    rollup = [(alias, name, expr) for alias, name, expr in mdefs
              if _metric_agg_type(expr) in ("additive", "semi_additive")]
    direct = [(alias, name, expr) for alias, name, expr in mdefs
              if _metric_agg_type(expr) == "non_additive"]
    if rollup:
        # non-additive metrics need direct scans of their own: leave them half
        cuboid_budget = MAX_PAIRS // 2 if direct else MAX_PAIRS
        for cuboid in _pack_cuboids(lowcard, card, CELL_CAP, cuboid_budget):
            budget -= 1
            try:
                stored += _cuboid_pairs(dataset_id, tbl, database, cuboid, rollup, now)
                covered.update(frozenset(p) for p in _combinations(cuboid, 2))
            except Exception as exc:
                skipped.append({"dimension": "|".join(cuboid), "reason": _failure_reason(exc)})
                logger.warning("DLM precompute: cuboid %s skipped for dataset %s: %s",
                               "|".join(cuboid), dataset_id, _failure_reason(exc))
    pairs: List[tuple] = []
    for i in range(len(lowcard)):
        for k in range(i + 1, len(lowcard)):
            d1, d2 = sorted((lowcard[i], lowcard[k]))
            prod = card[d1] * card[d2]
            if prod <= CELL_CAP and (frozenset((d1, d2)) not in covered or direct):
                pairs.append((prod, d1, d2))
    pairs.sort()   # cheapest / smallest cell-count pairs first
    for _prod, d1, d2 in pairs[:budget]:
        # a pair the cuboids already rolled up only needs its non-additive metrics
        pair_defs = direct if frozenset((d1, d2)) in covered else mdefs
        gsel = ", ".join(f"{expr} AS {alias}" for alias, _n, expr in pair_defs)
        order = pair_defs[0][0]
        try:
            res = _execute_dataset_query(
                f"SELECT {_qid(d1)} AS g1, {_qid(d2)} AS g2, {gsel} FROM {tbl} "
                f"WHERE {_qid(d1)} IS NOT NULL AND {_qid(d2)} IS NOT NULL "
                f"GROUP BY {_qid(d1)}, {_qid(d2)} ORDER BY {order} DESC LIMIT {int(CELL_CAP)}", database)
            rows = res.get("rows") or res.get("rows_objects") or []
            if not rows:
                continue
            norm = [_row_vals(r) for r in rows]   # [g1, g2, m0, m1, ...]
            key = f"{d1}|{d2}"   # canonical (lexicographic) pair key
            for j, (_a, name, _e) in enumerate(pair_defs):
                out = [[_json_scalar(rv[0]), _json_scalar(rv[1]),
                        _json_scalar(rv[j + 2] if j + 2 < len(rv) else None)] for rv in norm]
                _store_answer(dataset_id, name, key, [d1, d2, name], out, now)
                stored += 1
        except Exception as exc:
            skipped.append({"dimension": f"{d1}|{d2}", "reason": _failure_reason(exc)})
            logger.warning("DLM precompute: pair %s|%s skipped for dataset %s: %s", d1, d2, dataset_id, _failure_reason(exc))
            continue

    # 4) sketch cuboid — for non-additive COUNT(DISTINCT) metrics, build ONE base
    #    HyperLogLog cuboid over the low-card dims. Any sub-combo of those dims
    #    (all 2^k filter subsets — including the 3+ filter cases the exact combos
    #    above don't materialize) is then answered by unioning register vectors in
    #    Python: ~1-2% error, no live scan. This is the "big-dataset grain" story.
    try:
        stored += _build_sketch_cuboids(dataset_id, database, schema, fact,
                                        columns, metrics, card, spec)
    except Exception:
        pass
    return stored


_DAY_CELL_CAP = 5000        # days of history one scan may enumerate (13+ years)
_CUBOID_MAX_KEYS = 3        # GROUP BY keys per cuboid scan. Measured on the 504M-row table through
                            # ADLS: two string keys ~80 s, four exceed the 300 s build bound; the
                            # Engine's per-key cost sets this, and it rises when that falls.
_CUBOID_CELL_CAP = 100_000  # cells a cuboid may enumerate (result rows through the bridge)


def _cell_number(v: Any) -> Any:
    """A cell value as a number for addition, integers kept exact (a rolled-up
    SUM of an Int64 column stays an int, as a direct scan would return it)."""
    import decimal
    if v is None or isinstance(v, bool):
        return None
    if isinstance(v, int):
        return v
    if isinstance(v, float):
        return v
    if isinstance(v, decimal.Decimal):
        return int(v) if v == v.to_integral_value() else float(v)
    try:
        return int(str(v))
    except ValueError:
        try:
            return float(str(v))
        except ValueError:
            return None


def _combinations(items: List[str], r: int) -> List[tuple]:
    import itertools
    return list(itertools.combinations(items, r))


def _pack_cuboids(dims: List[str], card: Dict[str, int], pair_cap: int,
                  budget: int = 12) -> List[List[str]]:
    """Choose the cuboid scans that cover the most dimension pairs within the
    scan budget: a greedy set cover over candidate cuboids of two to
    _CUBOID_MAX_KEYS dims whose enumerated cells stay under _CUBOID_CELL_CAP.
    Only pairs a direct scan would store (cell product under *pair_cap*) count.
    Every scan costs the same full pass over the table whatever it groups by,
    so the measure is pairs newly covered per scan, ties to the smaller
    cuboid. Deterministic for a given dataset."""
    usable = sorted((d for d in dims if card.get(d)), key=lambda d: (card[d], d))
    wanted = {frozenset((a, b)) for a, b in _combinations(usable, 2) if card[a] * card[b] <= pair_cap}
    candidates = []
    for size in range(2, min(_CUBOID_MAX_KEYS, len(usable)) + 1):
        for combo in _combinations(usable, size):
            cells = 1
            for d in combo:
                cells *= card[d]
            if cells <= _CUBOID_CELL_CAP:
                candidates.append((list(combo), cells))
    chosen: List[List[str]] = []
    covered: set = set()
    while wanted - covered and len(chosen) < budget:
        best, best_gain, best_cells = None, 0, 0
        for combo, cells in candidates:
            gain = sum(1 for p in _combinations(combo, 2) if frozenset(p) in wanted and frozenset(p) not in covered)
            if gain > best_gain or (gain == best_gain and best is not None and cells < best_cells):
                best, best_gain, best_cells = combo, gain, cells
        if not best:
            break
        chosen.append(best)
        covered.update(frozenset(p) for p in _combinations(best, 2))
    return chosen


def _cuboid_pairs(dataset_id: str, tbl: str, database: str, dims: List[str],
                  mdefs: List[tuple], now: str) -> int:
    """One GROUP BY over *dims*; every pair among them is rolled up exactly from
    the cells (SUM/COUNT by addition, MIN/MAX by nesting) and stored under the
    canonical 'a|b' key with the same shape a direct pair scan produces:
    [g1, g2, metric] ordered by the first metric descending, capped."""
    gsel = ", ".join(f"{expr} AS {alias}" for alias, _n, expr in mdefs)
    keys = ", ".join(_qid(d) for d in dims)
    where = " AND ".join(f"{_qid(d)} IS NOT NULL" for d in dims)
    res = _execute_dataset_query(
        f"SELECT {keys}, {gsel} FROM {tbl} WHERE {where} GROUP BY {keys} LIMIT {_CUBOID_CELL_CAP + 1}",
        database)
    rows = [_row_vals(r) for r in (res.get("rows") or res.get("rows_objects") or [])]
    if len(rows) > _CUBOID_CELL_CAP:
        raise RuntimeError(f"cuboid over {len(dims)} dimensions exceeds {_CUBOID_CELL_CAP} cells")
    n = len(dims)
    stored = 0
    for j, (_alias, name, expr) in enumerate(mdefs):
        kind = _metric_agg_type(expr)
        fold = (lambda a, b: a + b) if kind == "additive" else \
               (min if expr.strip().upper().startswith("MIN(") else max)
        for a, b in _combinations(list(range(n)), 2):
            cells: Dict[tuple, Any] = {}
            for row in rows:
                v = _cell_number(row[n + j]) if kind == "additive" else row[n + j]
                if v is None:
                    continue
                key = (row[a], row[b])
                cells[key] = v if key not in cells else fold(cells[key], v)
            # first-metric-desc order, as a direct pair scan stores it; non-numeric
            # (MIN/MAX of text) keeps cell order
            ordered = sorted(cells.items(), key=lambda kv: -kv[1] if isinstance(kv[1], (int, float)) else 0)
            out = [[_json_scalar(g1), _json_scalar(g2), _json_scalar(v)] for (g1, g2), v in ordered[:5000]]
            d1, d2 = sorted((dims[a], dims[b]))
            if d1 != dims[a]:
                out = [[r[1], r[0], r[2]] for r in out]
            _store_answer(dataset_id, name, f"{d1}|{d2}", [d1, d2, name], out, now)
            stored += 1
    return stored


def _store_answer(dataset_id: str, metric_name: str, group_col: str,
                  cols: List[str], rows: List[list], now: str) -> None:
    state = _RETIREMENT_BUILD.get()
    if state is not None:
        if len(state.answers) >= _MAX_COMPILED_INDEX_ROWS:
            raise RuntimeError("Compiled DLM answer index exceeds its row bound")
        answer = {"metric_name": metric_name, "group_col": group_col,
                  "columns": cols, "rows": rows, "computed_at": now}
        state.answers.append(answer)
        state.answer_sets.setdefault(str(dataset_id), []).append(answer)
        return
    meta.execute(
        "INSERT INTO dlm_answers (id, dataset_id, metric_name, group_col, columns, rows, computed_at) "
        "VALUES (@param0,@param1,@param2,@param3,@param4,@param5,@param6) "
        "ON CONFLICT (dataset_id, metric_name, group_col) DO UPDATE SET "
        "columns = EXCLUDED.columns, rows = EXCLUDED.rows, computed_at = EXCLUDED.computed_at",
        [str(uuid.uuid4()), dataset_id, metric_name, group_col,
         json.dumps(cols), json.dumps(rows, default=str), now])


def _row_vals(r) -> list:
    return list(r.values()) if isinstance(r, dict) else list(r)


def _json_scalar(v: Any) -> Any:
    import decimal
    import datetime as _dt
    if isinstance(v, decimal.Decimal):
        return float(v)
    if isinstance(v, (_dt.date, _dt.datetime)):
        return v.isoformat()
    return v


# --------------------------------------------------------------------------- #
# sketch cuboids — mergeable HLL for non-additive COUNT(DISTINCT)              #
# --------------------------------------------------------------------------- #

def _distinct_col(expr: str) -> Optional[str]:
    """The single column inside a ``COUNT(DISTINCT <col>)`` metric, or None if the
    metric isn't a plain distinct-count (only a bare column can be hashed per-row
    into a sketch; distinct-of-an-expression is left to the live path)."""
    m = re.search(r"count\s*\(\s*distinct\s+(.+?)\s*\)", expr or "", re.I)
    if not m:
        return None
    col = m.group(1).strip().strip('"').strip('`').strip("[]")
    if "." in col:                      # strip a table/alias qualifier: t.user_id
        col = col.split(".")[-1].strip('"').strip('`').strip("[]")
    return col if re.match(r"^[A-Za-z_][A-Za-z0-9_ ]*$", col) else None


def _row_filters(ds: dict) -> List[Dict[str, Any]]:
    """The dataset's own row predicates, validated.

    Stored on the dataset as structured clauses rather than SQL, and read back
    the same way: a clause naming no column, or carrying anything but a string
    column name, is dropped rather than rendered. The operator is whitelisted
    by the dialect, so an unknown one degrades to equality instead of reaching
    the statement.
    """
    out: List[Dict[str, Any]] = []
    for clause in (ds.get("row_filters") or []):
        if not isinstance(clause, dict):
            continue
        column = clause.get("column")
        if not isinstance(column, str) or not column.strip():
            continue
        out.append(clause)
    return out


def _pg_register_sql(tbl: str, dims: List[str], dcol: str) -> str:
    """Postgres SQL that extracts per-cell HLL registers in ONE scan: hash each
    row's distinct-column value, take the top P bits as the register index and the
    run of leading zeros in the rest as rho, then MAX(rho) per (cell, register).
    Pure SQL — no `hll` extension (Azure Flexible Server doesn't ship it)."""
    dim_sel = ", ".join(_qid(d) for d in dims)
    dc = _qid(dcol)
    p, rb = hll.P, hll.RBITS
    return (
        f"WITH h AS (SELECT {dim_sel}, "
        f"hashtextextended(CAST({dc} AS text), 0)::bit(64) AS b "
        f"FROM {tbl} WHERE {dc} IS NOT NULL), "
        f"e AS (SELECT {dim_sel}, "
        f"substring(b from 1 for {p})::text AS reg, "
        f"CASE WHEN position('1' in substring(b from {p + 1} for {rb})::text) = 0 "
        f"THEN {rb + 1} ELSE position('1' in substring(b from {p + 1} for {rb})::text) END AS rho "
        f"FROM h) "
        f"SELECT {dim_sel}, reg, MAX(rho) AS rho FROM e GROUP BY {dim_sel}, reg"
    )


def _store_sketch(dataset_id: str, metric_name: str, dims: List[str],
                  cell_key: str, registers: str, now: str) -> None:
    meta.execute(
        "INSERT INTO dlm_sketch (id, dataset_id, metric_name, dims, cell_key, registers, computed_at) "
        "VALUES (@param0,@param1,@param2,@param3,@param4,@param5,@param6)",
        [str(uuid.uuid4()), dataset_id, metric_name, json.dumps(dims), cell_key, registers, now])


def _build_sketch_cuboids(dataset_id: str, database: str, schema: str, fact: Optional[str],
                          columns: List[dict], metrics: List[dict],
                          card: Dict[str, int], spec: Optional[dict]) -> int:
    """Build + store a base HLL sketch cuboid per non-additive COUNT(DISTINCT)
    metric, at the grain of the low-card precomputed dims. Returns the number of
    cuboids built. Postgres-only (register SQL is dialect-specific); other engines
    skip cleanly — the live path is unchanged for them."""
    import database.pool as pool
    if _RETIREMENT_BUILD.get() is not None:
        return 0
    if not fact:
        return 0
    try:
        engine = pool.get_connection_pool(database).db_type
    except Exception:
        engine = None
    if engine != "postgresql":
        return 0

    dmetrics = []
    for m in metrics:
        name = m.get("name") or m.get("metric_name")
        dcol = _distinct_col(m.get("expression") or "")
        if name and dcol:
            dmetrics.append((name, dcol))
    if not dmetrics:
        return 0

    # Cuboid grain = low-card precomputed dims, greedily smallest-first until the
    # cell product hits the cap. High-card dims (ids, city, user) are never axes —
    # they're what you count-distinct or filter live. Needs >=2 dims: single-dim
    # distincts are already served exactly from the per-dim breakdowns.
    # Only genuinely low-card dims are axes. card[d] is the (LIMIT-capped) breakdown
    # row count; requiring < HIGH_CARD both keeps the cuboid small AND guarantees the
    # breakdown wasn't truncated, so a high-card dim can't slip in with a capped count.
    SKETCH_MAX_CELLS, SKETCH_MAX_DIMS, HIGH_CARD = 8000, 6, 500
    dspec = (spec or {}).get("dimensions") or {}
    lowcard = sorted((d for d in card if 0 < card[d] < HIGH_CARD), key=lambda d: card[d])
    dims: List[str] = []
    prod = 1
    for d in lowcard:
        if len(dims) >= SKETCH_MAX_DIMS or (dspec.get(d) or {}).get("hidden"):
            continue
        if prod * card[d] > SKETCH_MAX_CELLS:
            continue
        dims.append(d)
        prod *= card[d]
    if len(dims) < 2:
        return 0

    tbl = f"{_qid(schema)}.{_qid(fact)}" if schema else _qid(fact)
    now = _now_iso()
    built = 0
    ndim = len(dims)
    for name, dcol in dmetrics:
        try:
            res = _execute_dataset_query(_pg_register_sql(tbl, dims, dcol), database)
        except Exception:
            continue
        rows = res.get("rows") or res.get("rows_objects") or []
        if not rows:
            continue
        # fold (cell, register) -> max rho into a full register vector per cell
        cells: Dict[str, bytearray] = {}
        for r in rows:
            rv = _row_vals(r)
            if len(rv) < ndim + 2:
                continue
            ck = json.dumps([_json_scalar(v) for v in rv[:ndim]], default=str)
            try:
                reg = int(str(rv[ndim]), 2)      # register-index bits -> int
                rho = int(rv[ndim + 1])
            except (ValueError, TypeError):
                continue
            buf = cells.get(ck)
            if buf is None:
                buf = hll.empty()
                cells[ck] = buf
            if 0 <= reg < hll.M and rho > buf[reg]:
                buf[reg] = rho
        if not cells:
            continue
        meta.execute("DELETE FROM dlm_sketch WHERE dataset_id = @param0 AND metric_name = @param1",
                     [dataset_id, name])
        _store_sketch(dataset_id, name, dims, "", json.dumps({"p": hll.P, "dims": dims}), now)
        for ck, buf in cells.items():
            _store_sketch(dataset_id, name, dims, ck, hll.to_sparse(buf), now)
        built += 1
    return built


def get_dlm(dataset_id: str, actor: Optional[str] = None, role: str = "Viewer",
            *, context=None) -> Optional[Dict[str, Any]]:
    """Return the compiled artifact row (manifest/rollups parsed) or None."""
    if not actor:
        raise RuntimeError("PostgreSQL-free DLM reads require actor identity")
    from services import dlm_compiled_artifact
    try:
        return dlm_compiled_artifact.read(str(dataset_id), actor, role, context=context)
    except dlm_compiled_artifact.DefinitionUnavailable:
        # This function answers with the artifact or None, and the
        # non-retirement branch below returns None for a dataset with no
        # row. A dataset that has never been compiled is that same absence,
        # so it answers the same way: the route turns None into a 404, and
        # _serving_artifact already has a branch for it. Propagating it
        # instead made /dlm/coverage fail outright whenever any one dataset
        # was not yet compiled.
        return None


def resolve_value(dataset_id: str, term: str, limit: int = 5,
                  exact_only: bool = False, actor: Optional[str] = None,
                  role: str = "Viewer") -> List[Dict[str, Any]]:
    """The no-LLM retrieval workhorse: map a term to the column + filter key it
    denotes. e.g. "anthropic" -> {column: provider, key_value: 'Anthropic'}.
    Exact-normalized match first; a prefix match is used as a fallback unless
    *exact_only* (the entity-filter path sets this, so "in" can't match "India").

    *exact_only* bars the close match as well as the prefix one. It used not
    to, and the consequence was severe rather than cosmetic: "chart" is one
    deleted letter from "Chat", a surface of the events table, so almost any
    request to draw something silently filtered the answer to `surface =
    'Chat'`. "Show me a chart of that" and "can i get a world map chart" both
    came back as "Charts Created - Chat is 0". Nothing warned anyone, because
    a guessed filter looks exactly like an asked-for one.

    Typo tolerance does not depend on this branch. A term that resolves to
    nothing reaches `_near_values`, which offers the value as a clarification
    ("users in north amerca" asks whether North America was meant) — which is
    the right answer for an inexact match anyway: ask, rather than quietly
    filter on a word the reader never typed."""
    if actor and _RETIREMENT_SERVING.get() is None:
        return _with_serving_identity(actor, role, lambda: resolve_value(
            dataset_id, term, limit, exact_only,
        ))
    ensure_tables()
    norm = _normalize(term)
    if not norm:
        return []
    norm = _VALUE_ALIASES.get(norm, norm)   # USA -> united states, etc.
    serving = _RETIREMENT_SERVING.get()
    if serving is not None:
        artifact = _serving_artifact(str(dataset_id)) or {}
        values = ((artifact.get("compiled_context") or {}).get("values") or [])
        rows = sorted((row for row in values if row.get("value_norm") == norm),
                      key=lambda row: row.get("freq", 0), reverse=True)
        if not rows and not exact_only and len(norm) >= 4:
            rows = sorted((row for row in values if str(row.get("value_norm") or "").startswith(norm)),
                          key=lambda row: row.get("freq", 0), reverse=True)
        if not rows and not exact_only and len(norm) >= 4:
            rows = _fuzzy_value(str(dataset_id), norm)
        return [_value_hit(row) for row in rows[:limit]]
    exact = meta.query(
        "SELECT element_key, value_text, key_column, key_value, freq "
        "FROM dlm_value_index WHERE dataset_id = @param0 AND value_norm = @param1 "
        "ORDER BY freq DESC",
        [str(dataset_id), norm],
    )
    rows = exact.get("rows_objects", exact.get("rows", []))
    if not rows and not exact_only and len(norm) >= 4:
        pref = meta.query(
            "SELECT element_key, value_text, key_column, key_value, freq "
            "FROM dlm_value_index WHERE dataset_id = @param0 AND value_norm LIKE @param1 "
            "ORDER BY freq DESC",
            [str(dataset_id), norm + "%"],
        )
        rows = pref.get("rows_objects", pref.get("rows", []))
    # typo tolerance: fuzzy-match against this dataset's values (japn -> japan).
    # Never under exact_only -- see the note above about "chart" and "Chat".
    if not rows and not exact_only and len(norm) >= 4:
        rows = _fuzzy_value(str(dataset_id), norm)
    return [_value_hit(r) for r in rows[:limit]]


def _indexed_values(dataset_id: str) -> List[dict]:
    """Every indexed value of a dataset, from the serving artifact or the index table."""
    if _RETIREMENT_SERVING.get() is not None:
        artifact = _serving_artifact(dataset_id) or {}
        cand = ((artifact.get("compiled_context") or {}).get("values") or [])
    else:
        res = meta.query(
            "SELECT element_key, value_text, value_norm, key_column, key_value, freq "
            "FROM dlm_value_index WHERE dataset_id = @param0", [dataset_id])
        cand = res.get("rows_objects", res.get("rows", []))
    return [c for c in cand if isinstance(c, dict)]


def _fuzzy_value(dataset_id: str, norm: str) -> List[dict]:
    """Close-match a (possibly misspelled) term against the dataset's indexed
    values using edit-distance ratio. 'paskistan' -> 'Pakistan'."""
    import difflib
    cand = _indexed_values(dataset_id)
    if not cand:
        return []
    by_norm = {}
    for c in cand:
        by_norm.setdefault(c.get("value_norm"), c)
    close = difflib.get_close_matches(norm, [k for k in by_norm if k], n=1, cutoff=0.84)
    return [by_norm[close[0]]] if close else []


def _near_score(term: str, value: str) -> float:
    """How closely a normalized term names a normalized value, word by word:
    the same stem ("finances" ~ "finance"), one bounded edit (the distance
    `_fuzzy_question` allows: one for short words, two for long ones), or a
    shared prefix of at least four letters covering three quarters of the
    shorter word ("finance" ~ "financial services"). 0 means not close."""
    words = [value] + (value.split() if " " in value else [])
    cap = 1 if len(term) < 8 else 2
    tstem = _stem(term)
    best = 0.0
    for w in words:
        if w == term:
            return 1.0
        if len(w) < 4:
            continue
        if _stem(w) == tstem:
            best = max(best, 0.95)
            continue
        d = _osa_distance(term, w, cap)
        if d <= cap:
            best = max(best, 0.9 - 0.1 * d)
            continue
        p = len(os.path.commonprefix([term, w]))
        if p >= 4 and p >= 0.75 * min(len(term), len(w)):
            best = max(best, 0.5 + 0.4 * p / max(len(term), len(w)))
    return best


def _near_values(dataset_id: str, term: str, limit: int = 5) -> List[Dict[str, Any]]:
    """The indexed values a term nearly names, closest first, then most frequent
    — the candidates a clarification offers when "finance" resolves to nothing
    but Financial Services is one edit-and-a-suffix away. One entry per
    (value, column); empty when nothing is close."""
    norm = _normalize(term)
    norm = _VALUE_ALIASES.get(norm, norm)
    if len(norm) < 4:
        return []
    scored: List[tuple] = []
    seen: set = set()
    for r in _indexed_values(dataset_id):
        vn = str(r.get("value_norm") or "")
        hit = _value_hit(r)
        key = (vn, _hit_column(hit))
        if not vn or key in seen:
            continue
        seen.add(key)
        s = _near_score(norm, vn)
        if s > 0:
            scored.append((-s, -_num(r.get("freq")), len(scored), hit))
    scored.sort(key=lambda t: t[:3])
    return [hit for _s, _f, _i, hit in scored[:limit]]


# Words that carry no routing signal: the quantifiers a question wraps every
# measure in, the two extremes, and the grouping cue.
#
# This used to be a shorter hand-written list, and the words it was missing are
# the ones that made it necessary. "average" and "number" were discounted by
# the metric matcher (`_GENERIC_METRIC_TOKENS`) and worth x3 to the router, so
# "average deaths by country" scored a metric hit against a telemetry dataset
# whose measure is "Average latency", cleared the floor on that word alone, and
# tied with the dataset that actually holds deaths. A word cannot be noise at
# one stage and evidence at another; the sets are now the same set.
_ROUTE_NOISE = frozenset(_GENERIC_METRIC_TOKENS) | frozenset({"max", "min", "by"})
_ROUTE_FLOOR = 2  # reject routing on a single stray generic-word match

_ROUTE_NOISE_STEMS = None


def _stem_set(tokens: set) -> set:
    return {_stem(t) for t in tokens}


def _without_noise(tokens: set) -> set:
    """`tokens` minus the routing noise, by stem as well as by spelling.

    Subtracting the words alone left a hole: the scorer matches stems next, so
    a measure named "Totals" survived the subtraction as `totals` and still
    met the question's "total" on the stem pass.
    """
    global _ROUTE_NOISE_STEMS
    if _ROUTE_NOISE_STEMS is None:
        _ROUTE_NOISE_STEMS = frozenset(_stem(t) for t in _ROUTE_NOISE)
    return {t for t in tokens
            if t not in _ROUTE_NOISE and _stem(t) not in _ROUTE_NOISE_STEMS}


def route(question: str, limit: int = 3, actor: Optional[str] = None,
          role: str = "Viewer") -> List[Dict[str, Any]]:
    """CLM-over-CLMs (weighted lexical): rank datasets by how strongly the
    question matches each dataset's metrics (x3), indexed values (x2), name (x4)
    and columns (min(hits,3)). A floor prevents a single generic word from routing
    (which sent 'USA consumption' to the AI leaderboard). Discrete-code routing
    at v2."""
    if actor and _RETIREMENT_SERVING.get() is None:
        return _with_serving_identity(actor, role, lambda: route(question, limit))
    ensure_tables()
    q_tokens = set(_tokenize(question))
    if not q_tokens:
        return []
    q_stems = _stem_set(q_tokens)

    value_hits = _value_dataset_hits(q_tokens)  # dataset_id -> count of value matches
    serving_artifacts = _serving_artifacts() if _RETIREMENT_SERVING.get() is not None else None
    arts = ({"rows_objects": [{"dataset_id": item.get("dataset_id"), "manifest": item.get("manifest")}
                               for item in serving_artifacts]}
            if serving_artifacts is not None else meta.query("SELECT dataset_id, manifest FROM dlm_artifact", []))
    ranked: List[Dict[str, Any]] = []
    for a in arts.get("rows_objects", arts.get("rows", [])):
        did = str(a.get("dataset_id"))
        manifest = _loads(a.get("manifest")) or {}
        metric_toks: set = set()
        for m in manifest.get("metrics", []) or []:
            metric_toks |= set(_tokenize(m.get("name"))) | set(_tokenize(m.get("expression"))) | set(m.get("synonyms") or [])
        col_toks: set = set()
        for c in manifest.get("columns", []) or []:
            col_toks |= set(_tokenize(c.get("name"))) | set(c.get("synonyms") or [])
        name_toks = set(_tokenize(manifest.get("name")))
        metric_toks = _without_noise(metric_toks)
        col_toks = _without_noise(col_toks)
        name_toks = _without_noise(name_toks)

        # Match both exact and stemmed tokens for better recall
        m_hit = q_tokens & metric_toks | (q_stems & _stem_set(metric_toks))
        n_hit = q_tokens & name_toks | (q_stems & _stem_set(name_toks))
        c_hit = q_tokens & col_toks | (q_stems & _stem_set(col_toks))
        v_hit = value_hits.get(did, 0)
        # Name hits are the strongest signal — a question containing "taxi"
        # should route to the taxi dataset even if other datasets have matching
        # entity values (like "india" appearing in climate data).
        # Cap column hits at 3 so broad datasets (14 columns) don't dominate
        # narrow ones (3 columns) on generic tokens.
        score = 3 * len(m_hit) + 2 * v_hit + 4 * len(n_hit) + min(len(c_hit), 3)
        if score >= _ROUTE_FLOOR:
            # Tiebreaker: prefer narrower datasets (fewer columns → more focused)
            col_count = len(manifest.get("columns") or [])
            ranked.append({
                "dataset_id": did,
                "score": score,
                "specificity": 1000 - col_count,  # higher = narrower
                "matched": sorted(m_hit | n_hit | c_hit),
                "value_matches": v_hit,
                "summary": manifest.get("name"),
            })
    ranked.sort(key=lambda x: (x["score"], x.get("specificity", 0)), reverse=True)
    return ranked[:limit]


def _value_dataset_hits(q_tokens: set) -> Dict[str, int]:
    """Which datasets have an indexed value equal to one of the question tokens
    (e.g. 'japan', 'anthropic') — a strong routing signal."""
    toks = [t for t in q_tokens if len(t) >= 3]
    if not toks:
        return {}
    if _RETIREMENT_SERVING.get() is not None:
        wanted = set(toks)
        out = {}
        for artifact in _serving_artifacts():
            values = ((artifact.get("compiled_context") or {}).get("values") or [])
            count = sum(1 for row in values if row.get("value_norm") in wanted)
            if count:
                out[str(artifact.get("dataset_id"))] = count
        return out
    placeholders = ",".join(f"@param{i}" for i in range(len(toks)))
    try:
        res = meta.query(
            f"SELECT dataset_id, COUNT(*) AS n FROM dlm_value_index "
            f"WHERE value_norm IN ({placeholders}) GROUP BY dataset_id", list(toks))
    except Exception:
        return {}
    out: Dict[str, int] = {}
    for r in res.get("rows_objects", res.get("rows", [])):
        if isinstance(r, dict):
            try:
                out[str(r.get("dataset_id"))] = int(r.get("n") or 0)
            except Exception:
                continue
    return out


# --------------------------------------------------------------------------- #
# builders                                                                     #
# --------------------------------------------------------------------------- #


def _value_inventory(dataset_id: str, database: str, schema: str, columns: List[dict],
                     dimensions: List[dict], snapshots: Dict[str, dict],
                     stats_supported: bool, cube_dims: Optional[set] = None,
                     indexable: Optional[set] = None) -> List[Dict[str, Any]]:
    """Which dimension values the DLM can recognise. With catalog statistics the
    index is built from them plus bounded scans; a native KaveonDB catalog has
    no pg_stats but runs the same bounded distinct scan on the Engine, so its
    datasets resolve entities ("in India") exactly like PostgreSQL ones. Other
    external sources without statistics get no index rather than a full scan.

    `indexable` is the set of dimensions the Engine's statistics say are
    low-cardinality enough to enumerate; when it is given, no other column is
    even considered, so a free-text or identifier column is never scanned."""
    if stats_supported:
        return _build_value_index(dataset_id, database, schema, columns, dimensions, snapshots,
                                  indexable=indexable)
    if _native_catalog(database):
        return _build_value_index(dataset_id, database, schema, columns, dimensions, {},
                                  cube_dims=cube_dims, indexable=indexable)
    return []


def _build_value_index(dataset_id: str, database: str, schema: str, columns: List[dict],
                       dimensions: List[dict], snapshots: Dict[str, dict],
                       cube_dims: Optional[set] = None,
                       indexable: Optional[set] = None) -> List[Dict[str, Any]]:
    """Enumerate the values of each low-cardinality dimension. A bounded GROUP BY
    scan is the primary source — it returns the COMPLETE set exactly, which
    matters for uniformly-distributed dims (e.g. covid 'country' in a daily
    panel) where pg_stats most_common_vals only samples a few. pg_stats is used
    just to pre-skip clearly high-cardinality columns (ids, free text) so we
    never scan those. Falls back to most_common_vals if the scan can't run."""
    key_by_dim = _dim_key_columns(dimensions)
    out: List[Dict[str, Any]] = []
    for col in columns:
        if not col.get("is_dimension"):
            continue
        table = (col.get("table_name") or "").strip()
        cname = (col.get("column_name") or col.get("name") or "").strip()
        if not (cname and table):
            continue
        if indexable is not None and cname not in indexable:
            continue
        ek = profiler.column_key(schema, table, cname)
        snap = snapshots.get(ek)

        # pre-skip high-cardinality columns using the cheap pg_stats estimate
        if snap:
            prof = _loads(snap.get("profile")) or {}
            est = _estimate_distinct(prof.get("n_distinct"), snap.get("row_count") or 0)
            if est is not None and est > _MAX_CARDINALITY_FOR_VALUES:
                continue

        # complete, exact values via bounded scan (returns None if > cap or fails);
        # a dimension the Engine's cube declares is one context answer, no scan
        pairs = _scan_distinct(database, schema, table, cname, _MAX_CARDINALITY_FOR_VALUES,
                               cube_dim=bool(cube_dims and cname in cube_dims))
        source = "scan.group_by"
        if pairs is None:               # scan unavailable — fall back to pg_stats sample
            pairs = []
            if snap:
                prof = _loads(snap.get("profile")) or {}
                rc = snap.get("row_count") or 0
                vals = _parse_pg_array(prof.get("most_common_vals"))
                freqs = _parse_pg_floats(prof.get("most_common_freqs"))
                pairs = [(v, (freqs[i] if i < len(freqs) else 0.0) * float(rc or 0))
                         for i, v in enumerate(vals)]
                source = "pg_stats.most_common_vals"

        if not pairs:
            continue
        key_col = key_by_dim.get(table)
        for v, freq in pairs:
            if v is None or str(v).strip() == "":
                continue
            out.append({
                "id": str(uuid.uuid4()),
                "dataset_id": dataset_id,
                "element_key": ek,
                "value_text": str(v),
                "value_norm": _normalize(v),
                "key_column": key_col,
                "key_value": str(v),  # dimension label == filter value unless a key map exists
                "freq": float(freq or 0),
                "source": source,
            })
    return out


def _manifest(ds: dict, columns: List[dict], dimensions: List[dict],
              metrics: List[dict], shape: Optional[dict] = None, engine: bool = False,
              facts: Optional["auto_curation.TableFacts"] = None,
              spec: Optional[dict] = None) -> Dict[str, Any]:
    cols = [{
        "table": c.get("table_name"),
        "name": c.get("column_name") or c.get("name"),
        "type": c.get("data_type"),
        "is_dimension": bool(c.get("is_dimension")),
        "is_metric": bool(c.get("is_metric")),
        "semantic_type": c.get("semantic_type"),
        "synonyms": _synonyms_for(c.get("column_name") or c.get("name") or ""),
    } for c in columns]
    joins = [{
        "dim_table": d.get("dimension_table") or d.get("table_name"),
        "fact_key": d.get("fact_key"),
        "join_key": d.get("join_key"),
        "join_condition": d.get("join_condition"),
        "display_name": d.get("display_name") or d.get("dim_name"),
    } for d in dimensions]
    mets = [{
        "name": m.get("name") or m.get("metric_name"),
        "expression": m.get("expression"),
        "type": m.get("metric_type"),
        "format": m.get("format"),
        "synonyms": _synonyms_for(m.get("name") or m.get("metric_name") or ""),
    } for m in metrics]
    return {
        "dataset_id": ds.get("id"),
        "name": ds.get("dataset_name") or ds.get("name"),
        "fact_table": ds.get("table_name") or ds.get("fact_table"),
        "schema": ds.get("schema_name"),
        "date_column": ds.get("date_column"),
        "grain": ds.get("date_column"),
        "columns": cols,
        "joins": joins,
        "metrics": mets,
        "context_spec": spec if spec is not None else _suggest_spec(
            columns, metrics, shape=shape, engine=engine, facts=facts),
        **({"engine": {"source": datasets_svc.source_binding(ds.get("source")), "shape": shape}} if engine else {}),
    }


def _qid(x: str) -> str:
    return '"' + str(x).replace('"', '""') + '"'


# Every build-time query is bounded: a build that cannot finish inside the
# bound falls back (pg_stats sample, no value index, no precomputed answer)
# instead of holding a connection for hours. Distinct scans get a tighter
# bound because there is one per dimension.
_BUILD_QUERY_TIMEOUT_SECONDS = 300
_SCAN_TIMEOUT_SECONDS = 120


def _scan_distinct(database: str, schema: str, table: str, column: str,
                   cap: int, cube_dim: bool = False) -> Optional[List[tuple]]:
    """Bounded generate-time distinct scan for a column whose table has no
    catalog stats (a view, or never analyzed). Returns [(value, count), ...] or
    None if the column is high-cardinality (> cap) or the scan fails. Works on
    views. One-time cost, at generate — never on the query path.

    `cube_dim` names a dimension the Engine's declared shape holds: the
    statement is then the plain grouped count the cube answers from its
    cells (no null test, no ordering, no limit — each of which sends the
    planner to the row path), and the null key, order and cap are applied
    here; the dimension's declared cap bounds the rows."""
    import database.pool as pool
    if cube_dim:
        d = dialects.ENGINE
        sql = (f"SELECT {d.ident(column)} AS v, COUNT(*) AS c FROM {d.relation(schema, table)} "
               f"GROUP BY {d.ident(column)}")
    else:
        tbl = f"{_qid(schema)}.{_qid(table)}" if schema else _qid(table)
        qcol = _qid(column)
        sql = (f"SELECT {qcol} AS v, COUNT(*) AS c FROM {tbl} "
               f"WHERE {qcol} IS NOT NULL GROUP BY {qcol} ORDER BY c DESC LIMIT {int(cap) + 1}")
    try:
        res = _execute_dataset_query(sql, database, timeout_seconds=_SCAN_TIMEOUT_SECONDS)
    except Exception:
        return None
    rows = res.get("rows_objects", res.get("rows", []))
    out: List[tuple] = []
    for r in rows:
        if isinstance(r, dict) and (not cube_dim or r.get("v") is not None):
            out.append((r.get("v"), _num(r.get("c"))))
    if cube_dim:
        out.sort(key=lambda pair: -pair[1])
    if len(out) > cap:      # high-cardinality — don't index values
        return None
    return out


def _scan_min_max(database: str, schema: str, table: str, column: str,
                  require_nonnull: Optional[List[str]] = None) -> Optional[tuple]:
    """MIN/MAX of a column via one aggregate. With *require_nonnull*, restricts to
    rows where ALL those columns are non-null — used to bound the date range to
    where the defined metrics actually have data (so a future placeholder row
    with null metrics doesn't stretch the range)."""
    import database.pool as pool
    tbl = f"{_qid(schema)}.{_qid(table)}" if schema else _qid(table)
    qcol = _qid(column)
    where = ""
    if require_nonnull:
        where = " WHERE " + " AND ".join(f"{_qid(c)} IS NOT NULL" for c in require_nonnull)
    try:
        res = _execute_dataset_query(f"SELECT MIN({qcol}) AS mn, MAX({qcol}) AS mx FROM {tbl}{where}", database)
    except Exception:
        return None
    rows = res.get("rows_objects", res.get("rows", []))
    if not rows or not isinstance(rows[0], dict):
        return None
    mn, mx = rows[0].get("mn"), rows[0].get("mx")
    if mn is None and mx is None:
        return None
    return (str(mn) if mn is not None else None, str(mx) if mx is not None else None)


def _num(v: Any) -> float:
    try:
        return float(v)
    except Exception:
        return 0.0


def _stats_rollup(database: str, schema: str, columns: List[dict], dimensions: List[dict],
                  snapshots: Dict[str, dict], metrics: Optional[List[dict]] = None,
                  date_column: Optional[str] = None,
                  fact_table: Optional[str] = None) -> Dict[str, Any]:
    cardinalities: Dict[str, Any] = {}
    freshest = None
    row_counts: Dict[str, Any] = {}
    for col in columns:
        table = (col.get("table_name") or "").strip()
        cname = (col.get("column_name") or col.get("name") or "").strip()
        if not (table and cname):
            continue
        snap = snapshots.get(profiler.column_key(schema, table, cname))
        if not snap:
            continue
        prof = _loads(snap.get("profile")) or {}
        cardinalities[f"{table}.{cname}"] = prof.get("n_distinct")
        if snap.get("row_count") is not None:
            row_counts[table] = snap.get("row_count")
        ra = snap.get("refreshed_at")
        if ra and (freshest is None or ra > freshest):
            freshest = ra
    metric_cols = _metric_columns(metrics or [], columns, date_column)
    return {
        "cardinalities": cardinalities,
        "row_counts": row_counts,
        "profiled_at": freshest,
        "date_range": _date_range(database, schema, columns, snapshots, date_column, fact_table, metric_cols),
    }


def _metric_columns(metrics: List[dict], columns: List[dict], date_column: Optional[str]) -> List[str]:
    """Underlying fact columns referenced by the dataset's defined metric
    expressions (e.g. SUM(primary_energy_consumption) -> primary_energy_consumption).
    Used to bound the date range to where those metrics actually have data."""
    colnames = {(c.get("column_name") or c.get("name") or "").strip() for c in columns}
    colnames.discard("")
    dc = (date_column or "").strip()
    out: List[str] = []
    seen: set = set()
    for m in metrics:
        for ident in re.findall(r"[A-Za-z_][A-Za-z0-9_]*", m.get("expression") or ""):
            if ident in colnames and ident != dc and ident not in seen:
                seen.add(ident)
                out.append(ident)
    return out


def _date_range(database: str, schema: str, columns: List[dict], snapshots: Dict[str, dict],
                date_column: Optional[str], fact_table: Optional[str],
                metric_cols: Optional[List[str]] = None) -> Optional[Dict[str, Any]]:
    """Min/max of the dataset's date column, bounded to where the defined metrics
    have data. ``basis='metric_coverage'`` means the range only spans rows where
    every defined-metric column is non-null (so a future placeholder row with
    empty metrics won't extend it — e.g. energy 'year' reaches 2025 but the
    consumption metric ends 2024). Falls back to the full column span
    (``basis='all_rows'``) when no metrics resolve."""
    if not date_column:
        return None
    dc = date_column.strip()
    # locate the table owning the date column; default to the fact table
    table = fact_table
    for col in columns:
        if (col.get("column_name") or col.get("name") or "").strip() == dc:
            table = (col.get("table_name") or table or "").strip()
            break
    if not table:
        return None

    # Metric-coverage range: exact MIN/MAX over rows where every defined metric
    # is present. One aggregate query at generate time; works on views.
    if metric_cols:
        mm = _scan_min_max(database, schema, table, dc, require_nonnull=metric_cols)
        if mm and (mm[0] is not None or mm[1] is not None):
            return {"column": dc, "min": mm[0], "max": mm[1], "approx": False, "basis": "metric_coverage"}

    # Fallback: full column span — zero-scan histogram / most_common_vals first.
    snap = snapshots.get(profiler.column_key(schema, table, dc))
    if snap:
        prof = _loads(snap.get("profile")) or {}
        bounds = _parse_pg_array(prof.get("histogram_bounds"))
        if bounds:
            return {"column": dc, "min": bounds[0], "max": bounds[-1], "approx": True, "basis": "all_rows"}
        vals = sorted(_parse_pg_array(prof.get("most_common_vals")))
        if vals:
            return {"column": dc, "min": vals[0], "max": vals[-1], "approx": True, "basis": "all_rows"}

    mm = _scan_min_max(database, schema, table, dc)
    if mm:
        return {"column": dc, "min": mm[0], "max": mm[1], "approx": False, "basis": "all_rows"}
    return None


# ── conversation ────────────────────────────────────────────────────────────
# A follow-up ("what about last year?", "filter that by …") carries no metric
# or dimension of its own. The client sends back the previous answer's frame and
# the merge below fills only the slots the new question leaves empty.
_FOLLOW_UP_RE = re.compile(
    r"^\s*(?:and|also|now|what about|how about|instead|same|only|just|but)\b"
    r"|\b(?:that|those|these|it|them|the same)\b", re.I)
_FUZZY_CUTOFF = 0.85

# A request to RE-PRESENT the answer already on screen: "give me a chart",
# "can you make a world map chart", "show that as a bar".
#
# These are follow-ups with none of the connectives or pronouns `_FOLLOW_UP_RE`
# looks for, so they were treated as new questions and re-routed -- and the
# words they are made of are the telemetry dataset's own metrics. That dataset
# measures `charts_created`, `queries_run` and `dashboards`, so "chart" scores
# against it at the x3 metric weight, and after two questions about COVID,
# "can you make a world map chart" answered
# `SELECT SUM(charts_created) FROM events.daily_user_activity` and timed out
# against a billion rows.
#
# Adding "chart" to the routing noise list would have been the wrong fix: that
# dataset's subject genuinely IS charts, and "how many charts were created last
# week" must still reach it. What separates the two is the REQUEST FORM -- an
# imperative to produce a picture, rather than a question about a quantity --
# so that is what this matches, and "how many charts..." does not match it.
_PRESENTATION_REQUEST = re.compile(
    r"^\s*(?:can|could|would|will|please|pls)?\s*(?:you\s+)?"
    r"(?:make|give|show|draw|plot|render|chart|graph|map|visuali[sz]e|turn|convert|display)\b"
    r".*\b(?:chart|graph|plot|map|table|dashboard|visuali[sz]ation|bar|line|pie|donut|scatter)\b"
    r"|\bas\s+a\s+(?:bar|line|pie|donut|scatter|map|table|chart|graph)\b",
    re.I,
)


# The same request with the verb left off: "pie chart", "world map", "a bar
# chart", "line graph please". `_PRESENTATION_REQUEST` needs a verb, and these
# carry none of the connectives or pronouns `_FOLLOW_UP_RE` looks for either,
# so they were re-routed as fresh questions -- and "chart" is a x3 metric hit
# against the usage dataset's `charts_created`, so "pie chart please" scored
# 3 there, took the dataset off the conversation, and answered
# SUM(charts_created).
#
# A rendering noun with a rendering TYPE beside it, and nothing else in the
# sentence but filler, is a request to redraw and nothing else. Both halves are
# required: the type word is what keeps a bare "charts" or "dashboards" out of
# this, since those are the usage dataset's own subject and must keep routing
# on their own merits.
_PRESENTATION_NOUNS = frozenset({
    "chart", "charts", "graph", "graphs", "plot", "plots", "map", "maps",
    "table", "tables", "visualisation", "visualization", "diagram", "diagrams",
})
_PRESENTATION_TYPES = frozenset({
    "bar", "line", "pie", "donut", "doughnut", "scatter", "area", "column",
    "stacked", "grouped", "horizontal", "vertical", "world", "map", "table",
    "heatmap", "treemap", "bubble", "kpi",
})
_PRESENTATION_FILLER = frozenset({
    "a", "an", "the", "it", "that", "this", "these", "those", "as", "in",
    "into", "to", "of", "for", "and", "or", "me", "my", "we", "i", "you",
    "can", "could", "would", "will", "please", "pls", "now", "instead",
    "again", "rather", "just", "only", "show", "make", "give", "get", "draw",
    "plot", "render", "display", "turn", "convert", "view", "format",
    "version", "same", "but",
})


def _asks_only_to_redraw(question: str) -> bool:
    """Whether the question asks for a different presentation of the answer
    already given, rather than for different data.

    Deliberately narrow: either a request to produce something AND the name of
    a presentation, or a sentence made of nothing but a presentation. "how many
    charts were created" is neither, so a genuine question about chart counts
    still routes on its own merits.
    """
    if _PRESENTATION_REQUEST.search(question or ""):
        return True
    tokens = set(_tokenize(question or ""))
    if not (tokens & _PRESENTATION_NOUNS) or not (tokens & _PRESENTATION_TYPES):
        return False
    return tokens <= (_PRESENTATION_NOUNS | _PRESENTATION_TYPES | _PRESENTATION_FILLER)


def _compiled_datasets() -> List[Dict[str, Any]]:
    """The datasets that have a ready DLM artifact, newest first — what a vague
    question can be about."""
    if _RETIREMENT_SERVING.get() is not None:
        return [{"dataset_id": str(a.get("dataset_id")),
                 "name": (a.get("manifest") or {}).get("name") or str(a.get("dataset_id"))}
                for a in _serving_artifacts() if a.get("status") == "ready"]
    ensure_tables()
    rows = meta.query("SELECT dataset_id, manifest FROM dlm_artifact WHERE status = 'ready' "
                      "ORDER BY built_at DESC", [])
    out: List[Dict[str, Any]] = []
    for row in rows.get("rows_objects", rows.get("rows", [])):
        manifest = _loads(row.get("manifest")) or {}
        out.append({"dataset_id": str(row.get("dataset_id")),
                    "name": manifest.get("name") or str(row.get("dataset_id"))})
    return out


def _dataset_names() -> List[str]:
    """Names of the datasets the DLM can answer for — the compiled artifacts, which
    is exactly the set routing considers."""
    if _RETIREMENT_SERVING.get() is not None:
        arts = {"rows_objects": [{"manifest": item.get("manifest")} for item in _serving_artifacts()]}
    else:
        arts = meta.query("SELECT manifest FROM dlm_artifact", [])
    names = []
    for a in arts.get("rows_objects", arts.get("rows", [])):
        name = (_loads(a.get("manifest")) or {}).get("name")
        if name:
            names.append(name)
    return sorted(names)


def _vocabulary_hit(question: str) -> bool:
    """True when any question token touches any dataset's vocabulary — metric,
    column, dataset name or indexed value. Zero hits means the question is about
    something Kaveon has no data for, which is a different answer from a near miss."""
    q_tokens = set(_tokenize(question))
    if not q_tokens:
        return False
    q_stems = _stem_set(q_tokens)
    if _value_dataset_hits(q_tokens):
        return True
    if _RETIREMENT_SERVING.get() is not None:
        arts = {"rows_objects": [{"manifest": item.get("manifest")} for item in _serving_artifacts()]}
    else:
        arts = meta.query("SELECT manifest FROM dlm_artifact", [])
    for a in arts.get("rows_objects", arts.get("rows", [])):
        manifest = _loads(a.get("manifest")) or {}
        toks: set = set(_tokenize(manifest.get("name")))
        for m in manifest.get("metrics", []) or []:
            toks |= set(_tokenize(m.get("name"))) | set(_tokenize(m.get("expression"))) | set(m.get("synonyms") or [])
        for c in manifest.get("columns", []) or []:
            toks |= set(_tokenize(c.get("name"))) | set(c.get("synonyms") or [])
        toks = _without_noise(toks)
        if q_tokens & toks or q_stems & _stem_set(toks):
            return True
    return False


def _dataset_vocabulary(metrics: List[dict], dims: List[dict], m_alias, d_alias) -> set:
    vocab: set = set()
    for m in metrics:
        name = m.get("name") or m.get("metric_name") or ""
        vocab |= set(_tokenize(name)) | set(_tokenize(m.get("expression") or "")) | set(_tokenize(" ".join(_syn(name, m_alias))))
    for d in dims:
        col = d.get("column_name") or d.get("name") or ""
        vocab |= set(_tokenize(col)) | set(_tokenize(" ".join(_syn(col, d_alias))))
    return {t for t in vocab if len(t) >= 3}


def _osa_distance(a: str, b: str, cap: int) -> int:
    """Optimal string alignment distance (insert, delete, substitute, adjacent
    transposition), abandoned early once every path exceeds `cap`."""
    if abs(len(a) - len(b)) > cap:
        return cap + 1
    prev2, prev = None, list(range(len(b) + 1))
    for i, ca in enumerate(a, 1):
        cur = [i] + [0] * len(b)
        for j, cb in enumerate(b, 1):
            cost = 0 if ca == cb else 1
            cur[j] = min(prev[j] + 1, cur[j - 1] + 1, prev[j - 1] + cost)
            if i > 1 and j > 1 and ca == b[j - 2] and a[i - 2] == cb:
                cur[j] = min(cur[j], prev2[j - 2] + 1)
        if min(cur) > cap:
            return cap + 1
        prev2, prev = prev, cur
    return prev[-1]


def _fuzzy_question(question: str, vocab: set) -> str:
    """Rewrite near-miss words to the closest vocabulary token by bounded edit
    distance: one edit (including a transposition) for words of four to seven
    letters, two for longer ones. Exact hits, short words, numbers and stopwords
    are left alone, so the rewrite can only turn a miss into a match."""
    if not vocab:
        return question
    known = _expand_tokens(vocab) | vocab
    ordered = sorted(vocab)
    def fix(m):
        word = m.group(0)
        low = word.lower()
        if len(low) < 4 or low.isdigit() or low in known or _stem(low) in known or low in _STOPWORDS:
            return word
        cap = 1 if len(low) < 8 else 2
        best, best_d = None, cap + 1
        for cand in ordered:
            d = _osa_distance(low, cand, cap)
            if d < best_d:
                best, best_d = cand, d
        return best if best is not None and best_d <= cap else word
    return re.sub(r"[A-Za-z][A-Za-z_]+", fix, question)


def _implicit_measures(columns: List[dict], named: List[dict]) -> List[dict]:
    """`SUM(col)` for each measure column no named metric already covers.

    A dataset declares its measures twice over: once as columns carrying
    `is_metric`, and again — optionally — as named metrics with expressions.
    Only the named ones reached the router, so a question naming a measure the
    dataset genuinely has, but nobody had named, matched nothing and fell
    through to whichever metric the fallback preferred. That is how "total
    deaths by country" came back as `COUNT(DISTINCT country)`: a wrong answer
    rather than a declined one, which is the failure this product exists not
    to make.

    A column already summed by a named metric is skipped, so curation keeps
    precedence and nothing is offered twice. The name is the column itself,
    which is what the question said and what the clarification will echo back.
    """
    covered = set()
    for metric in named:
        expression = (metric.get("expression") or "").upper()
        for match in re.finditer(r"\b(?:SUM|AVG|MIN|MAX|COUNT)\s*\(\s*(?:DISTINCT\s+)?([A-Z_][A-Z0-9_]*)",
                                 expression):
            covered.add(match.group(1).lower())
    implicit, seen = [], set()
    for column in columns:
        if not column.get("is_metric"):
            continue
        name = str(column.get("column_name") or column.get("name") or "")
        key = name.lower()
        if not name or key in covered or key in seen:
            continue
        seen.add(key)
        implicit.append({"name": name, "expression": f"SUM({name})",
                         "metric_type": "sum", "implicit": True})
    return implicit


def _rank_metrics(qset: set, metrics: List[dict], extra: Optional[Dict[str, List[str]]] = None) -> List[tuple]:
    """Every metric with its overlap score, best first, stable in dataset order.

    The distinctive overlap decides, because a question's quantifier words say
    nothing about which measure it wants -- "total" appears in half of them.
    But when two measures tie on the distinctive words, the quantifier is the
    only thing left that separates them: "total deaths" ties `total_deaths`
    against `new_deaths` on "deaths" alone, and the discarded word is exactly
    the one that chooses. So the full overlap is carried as a lower-order term
    -- it orders a tie without ever outranking a distinctive match, and it is
    only counted once the metric matched something distinctive, so a bare
    "total" still resolves to the default rather than to whichever measure
    happens to be called "Total something".

    A pair the question gives nothing to separate still scores equal, and the
    caller still asks which was meant.

    A match has to be anchored on one side or the other: the shared word must
    be one the question actually said, or one the metric is actually named or
    defined by. Both sides were being expanded through the seed lexicon and
    then intersected, so any two unrelated concepts sharing a single synonym
    matched — "churn by region" over a dataset of `revenue` and `orders`
    answered revenue, because `churn` expands to `turnover` and so does
    `revenue`. Neither side ever says the other's word, and a dataset without
    a churn measure must decline rather than substitute one. An honest synonym
    still matches: "sales by region" reaches `revenue` because the question
    said "sales" and the metric expands to it.
    """
    q = _distinctive(qset)
    q_own = {t for t in (qset | {_stem(t) for t in qset}) if t not in _GENERIC_METRIC_TOKENS}
    ranked = []
    named_match = False
    scored = []
    for m in metrics:
        name = m.get("name") or m.get("metric_name") or ""
        expression = m.get("expression") or ""
        titled = _name_tokens(name, extra)
        own = titled | set(_tokenize(expression))
        own |= {_stem(t) for t in own}
        words = set(_tokenize(name)) | set(_tokenize(expression)) | set(_syn(name, extra))
        expanded = _distinctive(words)
        m_own = {t for t in own if t not in _GENERIC_METRIC_TOKENS}
        anchored = (q_own & expanded) | (q & m_own)
        # What the metric is *called* against what it is *computed from*. A
        # ratio names a column in its denominator without being about it:
        # `Error Rate` is `SUM(errors) / SUM(actions)`, so "actions" matched it
        # exactly as well as it matched `Total Actions`, and a question naming
        # one measure outright became a three-way tie the reader had to break.
        title_words = {t for t in _distinctive(titled) | titled
                       if t not in _GENERIC_METRIC_TOKENS}
        by_name = bool(anchored & title_words)
        named_match = named_match or by_name
        # How much of the metric's own name the question left unsaid. "errors"
        # names every distinctive word of `Errors` and only half of `Error
        # Rate`, so the two are not equally named by it -- and a reader asked
        # to choose between them is being asked to repeat themselves.
        unsaid = len({t for t in set(_tokenize(name)) if t not in _GENERIC_METRIC_TOKENS}
                     - {t for t in qset | {_stem(t) for t in qset}})
        scored.append((m, len(anchored), len(qset & words), by_name, unsaid))
    for m, distinctive, overlap, by_name, unsaid in scored:
        # Where the question named a measure, a metric that matched only
        # through its expression is not a candidate: it is computed from the
        # column, not about it. Where nothing matched by name, expression
        # matches still rank as before, so a dataset whose measures are all
        # computed columns behaves exactly as it did.
        if named_match and not by_name:
            score = 0
        elif distinctive:
            # Tiers, widest first: how many distinctive words matched, then how
            # completely the question covered this metric's name, then the raw
            # overlap that lets a quantifier break what is otherwise a tie.
            score = (distinctive * _RANK_TIE_BREAK
                     - min(unsaid, _NAME_COMPLETENESS_CAP) * _NAME_COMPLETENESS
                     + overlap)
        else:
            score = 0
        ranked.append((m, score))
    ranked.sort(key=lambda t: -t[1])
    return ranked


# Wide enough that a quantifier overlap can never climb past one more
# distinctive word: no question carries this many tokens.
_RANK_TIE_BREAK = 1000
# Between those two tiers: an unsaid word of a metric's own name costs more
# than any raw overlap can recover, and less than one distinctive match. The
# cap keeps a long name from falling below a metric that matched one word
# fewer.
_NAME_COMPLETENESS = 100
_NAME_COMPLETENESS_CAP = 9


# "divided by" and "multiplied by" are arithmetic: the "by" belongs to the
# operator, not to a breakdown. Reading it as a grouping cue answered "energy
# consumption divided by population" with "No dimension of Climate energy
# matches the requested breakdown — break it down by which one?", a question
# about a breakdown the reader never asked for. "split by region" and "broken
# down by region" are groupings and stay ones.
_NOT_A_CUE = r"(?<!divided )(?<!multiplied )"
# The cue has to be followed by a word that could name a dimension. A number
# cannot: "deaths per 100k" and "deaths per 1 million people" are a
# normalisation, and reading the bare "per" as a grouping cue answered both
# with "No dimension of COVID matches the requested breakdown — break it down
# by which one?", a question whose every answer is wrong.
_GROUPING_CUE_RE = re.compile(r"\b" + _NOT_A_CUE + r"(?:by|per|across|for each)\s+[A-Za-z]", re.I)
_BY_PHRASE_RE = re.compile(r"\b" + _NOT_A_CUE +
                           r"(?:by|per|across|for each)\s+([A-Za-z][A-Za-z ,&]*)", re.I)


def _by_phrase(question: str) -> Optional[str]:
    """The words after "by" / "per" / "across" / "for each" — what the question
    wants the answer broken down by, or ordered by."""
    m = _BY_PHRASE_RE.search(question)
    return m.group(1) if m else None


def _dimension_naming_tokens(tokens: set, dims: List[dict]) -> set:
    """Of these tokens, the ones that name a dimension of this dataset outright.

    Stems on the question's side only, so "countries" reaches `country`
    without `country` reaching anything it is merely near. A multi-word column
    counts only when every word of it is present, which is the same subset
    test the grouping resolution trusts.
    """
    stems = {t: _stem(t) for t in tokens}
    naming: set = set()
    for d in dims:
        own = set(_tokenize(d.get("column_name") or d.get("name") or ""))
        if not own:
            continue
        matched = {t for t, s in stems.items() if t in own or s in own}
        if own <= {stems[t] for t in matched} | matched:
            naming |= matched
    return naming


def _grouping_only_tokens(question: str, dims: List[dict],
                          metrics: Optional[List[dict]] = None,
                          m_alias: Optional[Dict[str, List[str]]] = None) -> set:
    """Tokens whose only job in the question is to name the grouping dimension.

    Every word of a question was scored against its measures, the breakdown
    included, so "revenue by region" put "region" in front of a metric called
    `Regions` — `COUNT(DISTINCT region)` — and answered the count of regions
    rather than the revenue. A breakdown says how to split the answer, never
    what to measure.

    Which side of the cue holds the breakdown depends on the question. "revenue
    by region" measures before "by" and groups after it; "top 5 countries by
    total deaths" does the reverse, and there the phrase after "by" *is* the
    measure. So the breakdown is identified rather than assumed: the side that
    names a dimension of this dataset outright is the grouping, and when the
    phrase after the cue names a measure outright the head is read as the
    grouping instead.

    A word the question uses on both sides of the cue is left alone — in
    "orders by order date" the question says "order" about the measure too.
    """
    phrase = _by_phrase(question)
    if not phrase:
        return set()
    phrase_tokens = set(_tokenize(phrase))
    head_tokens = set(_tokenize(question[:question.lower().rindex(phrase.lower())]))
    # Stems on the other side too: "orders by order date" says the measure's
    # word as a plural, and a literal comparison would not notice.
    head_said = head_tokens | {_stem(t) for t in head_tokens}
    phrase_said = phrase_tokens | {_stem(t) for t in phrase_tokens}
    grouping = _dimension_naming_tokens(phrase_tokens, dims)
    if grouping:
        return {t for t in grouping if t not in head_said and _stem(t) not in head_said}
    # "top 5 regions by revenue": the measure is after the cue, so the
    # dimension in front of it is the breakdown and says nothing about which
    # measure was asked for.
    if metrics and _names_metric(phrase_tokens, metrics, m_alias):
        return {t for t in _dimension_naming_tokens(head_tokens, dims)
                if t not in phrase_said and _stem(t) not in phrase_said}
    return set()


def _name_tokens(name: str, extra: Optional[Dict[str, List[str]]] = None) -> set:
    """The tokens that name an element outright: its own words, their stems and
    its curated aliases — no seed-lexicon synonyms."""
    toks = set(_tokenize(name))
    for alias in (extra or {}).get(_normalize(name), []):
        toks |= set(_tokenize(alias))
    return toks | {_stem(t) for t in toks}


def _names_metric(phrase_tokens: set, metrics: List[dict],
                  m_alias: Optional[Dict[str, List[str]]] = None) -> bool:
    """True when the phrase names a measure outright ("by users" against a
    metric called Users): it is then the ordering key of a ranking, not a
    grouping. Quantifier words ("total", "count") never name a measure here."""
    want = {t for t in (phrase_tokens | {_stem(t) for t in phrase_tokens})
            if t not in _GENERIC_METRIC_TOKENS}
    for m in metrics:
        name = m.get("name") or m.get("metric_name") or ""
        if want & (_name_tokens(name, m_alias) - _GENERIC_METRIC_TOKENS):
            return True
    return False


def _names_dimension(phrase: str, dims: List[dict],
                     d_alias: Optional[Dict[str, List[str]]] = None) -> bool:
    """True when the phrase names a dimension outright — its own words, their
    stems, or a curated alias. Never a lexicon synonym and never a prefix
    guess, so this says "that word IS this column", not "that word is near
    it"."""
    toks = set(_tokenize(phrase))
    want = toks | {_stem(t) for t in toks}
    for d in dims:
        col = d.get("column_name") or d.get("name") or ""
        if col and want & _name_tokens(col, d_alias):
            return True
    return False


# Phrases that scope a question to everything rather than splitting it.
#
# The dimension words are deliberately absent: "across all countries" DOES want
# a row per country, and only the bare world/globe forms are scope. See the use
# site in the resolver — the same word carries both meanings, and what follows
# it is the only thing that separates them.
_WHOLE_SCOPE = re.compile(
    r"\b(?:across|around|in|for|over)\s+the\s+(?:whole\s+)?(?:world|globe|planet)\b"
    r"|\bworld\s?wide\b"
    r"|\bglobally\b"
    r"|\boverall\b"
    r"|\bin\s+total\b"
    r"|\baltogether\b"
    # The same claim in the first person. "by itself" and "on its own" say the
    # measure alone, not split — and the word after the grouping cue is a
    # pronoun, not a dimension, so "energy by itself" asked the reader which
    # dimension to break down by instead of answering the one number.
    r"|\bby\s+(?:itself|themselves|himself|herself)\b"
    r"|\bon\s+(?:its|their|his|her)\s+own\b"
    r"|\bin\s+aggregate\b"
    r"|\bas\s+a\s+whole\b"
    r"|\bacross\s+the\s+board\b"
    r"|\bin\s+(?:its|their)\s+entirety\b",
    re.I,
)


def _asks_for_the_whole(question: str) -> bool:
    """Whether the question scopes to everything rather than asking for a
    breakdown. "across the world" is scope; "across countries" is grouping."""
    return bool(_WHOLE_SCOPE.search(question or ""))


def _strip_scope_phrases(question: str) -> str:
    """The question without the phrase that says its scope.

    Cancelling the grouping cue was only half of it. The words of the scope
    phrase were still read as data: "world" in "total energy in the world" is
    the object of a filter preposition, so `_unresolved_terms` reported it as a
    word the dataset could not place and the question was refused outright —
    the breakdown correctly suppressed, the answer thrown away anyway. "in
    aggregate" and "in its entirety" failed the same way.

    A scope phrase says how much of the data to use, never what to measure, so
    it is taken out before anything is matched against it — the same reason a
    time expression and a rendering request are.
    """
    return _WHOLE_SCOPE.sub(" ", question or "")


def _group_by_candidates(question: str, dims: List[dict],
                         extra: Optional[Dict[str, List[str]]] = None,
                         metrics: Optional[List[dict]] = None,
                         m_alias: Optional[Dict[str, List[str]]] = None) -> List[str]:
    """All dimensions a 'by <x>' phrase could mean, in dataset order.

    A dimension named outright in the phrase ("by license") outranks one that
    only a synonym reaches ("segment" through a curated alias), so naming a
    column never provokes a question. A phrase that names a measure instead
    ("top 5 countries by users") is the ordering key of a ranking, and no
    lexicon synonym may turn it into a grouping — "users" used to reach
    acquisition_channel through the seed entry "acquisition ~ new user". Two
    dimensions named together ("by platform and deployment") are one
    two-dimension group, returned as the canonical pair key the precomputed
    answers use ("deployment|platform")."""
    phrase = _by_phrase(question)
    if not phrase:
        return []
    phrase_tokens = set(_tokenize(phrase))
    target = _expand_tokens(phrase_tokens)
    exact: List[str] = []
    loose: List[str] = []
    for d in dims:
        col = d.get("column_name") or d.get("name") or ""
        own = set(_tokenize(col))
        if own and own <= phrase_tokens:
            exact.append(col)
        elif target & _expand_tokens(own | set(_syn(col, extra))):
            loose.append(col)
    if len(exact) == 2 and re.search(r"\band\b|[,&]", phrase, re.I):
        return ["|".join(sorted(exact))]
    if exact:
        return exact
    if metrics and _names_metric(phrase_tokens, metrics, m_alias):
        return []
    return loose


def _column_named_by(phrase: Optional[str], columns: List[dict]) -> Optional[str]:
    """A column the phrase names outright — used to tell a user that "by
    locale" points at a column of the dataset that is not one of its dimensions,
    rather than pretending the phrase was never there."""
    if not phrase:
        return None
    named = set(_tokenize(phrase))
    named |= {_stem(t) for t in named}
    for c in columns:
        col = c.get("column_name") or c.get("name") or ""
        own = set(_tokenize(col))
        if own and (own <= named or {_stem(t) for t in own} <= named):
            return col
    return None


def _group_cols(group_col: Optional[str]) -> List[str]:
    """The column(s) behind a group key: one name, or a canonical 'a|b' pair."""
    return [c for c in (group_col or "").split("|") if c]


def _clarify(kind: str, prompt: str, options: List[Dict[str, str]], question: str,
             choices: Dict[str, str], dataset_id: str, ds: dict, t0: float) -> Dict[str, Any]:
    return {
        "ok": False,
        "reason": "clarify",
        "question_class": {"value": "clarify_value", "metric": "clarify_metric",
                           "dimension": "clarify_dimension"}.get(kind, "clarify_value"),
        "dataset_id": dataset_id,
        "dataset_name": ds.get("dataset_name") or ds.get("name"),
        "clarification": {"kind": kind, "prompt": prompt, "options": options},
        "resume": {"question": question, "choices": dict(choices)},
        "duration_ms": round((_time_mod.monotonic() - t0) * 1000, 1),
    }


def _dataset_label(ds: dict) -> str:
    return ds.get("dataset_name") or ds.get("name") or "this dataset"


def _unanswerable(dataset_id: str, ds: dict, question: str, t0: float, *, why: str,
                  closest: List[str], examples: Optional[List[str]] = None) -> Dict[str, Any]:
    """A question this dataset's spec genuinely cannot answer. It says why, and
    it offers the closest questions it *can* answer rather than answering a
    different question and hoping the number passes."""
    answer = why
    if closest:
        answer += " The closest it can answer: " + "; ".join(f'"{c}"' for c in closest) + "."
    if examples:
        answer += " Values it knows include " + ", ".join(examples) + "."
    return {
        "ok": False,
        "reason": "unanswerable",
        "question_class": "unanswerable",
        "dataset_id": dataset_id,
        "dataset_name": ds.get("dataset_name") or ds.get("name"),
        "question": question,
        "why": why,
        "closest": closest,
        "examples": examples or [],
        "answer": answer,
        "duration_ms": round((_time_mod.monotonic() - t0) * 1000, 1),
    }


def _closest_questions(spec: dict, dim_names: List[str], metrics: List[dict]) -> List[str]:
    """Three questions this spec can answer, written the way a person would ask
    them: the headline measure alone, broken down, and ranked."""
    metric = spec.get("default_metric") or next(
        ((m.get("name") or m.get("metric_name")) for m in metrics), None)
    if not metric:
        return []
    out = [f"total {metric.lower()}"]
    if dim_names:
        out.append(f"{metric.lower()} by {dim_names[0].replace('_', ' ')}")
        out.append(f"top 5 {dim_names[0].replace('_', ' ')} by {metric.lower()}")
    if (spec.get("time") or {}).get("latest"):
        out.append(f"{metric.lower()} over time")
    return out[:3]


def _near_names(term: str, names: List[str], alias_index) -> List[str]:
    """The named elements a term nearly names, closest first — the same bounded
    edit distance the value index uses, so "revenu" finds "Net revenue" and
    "sprockets" finds nothing."""
    norm = _normalize(term)
    if len(norm) < 4:
        return []
    scored: List[tuple] = []
    for name in names:
        if not name:
            continue
        candidates = {_normalize(name)} | {_normalize(t) for t in _tokenize(name)}
        candidates |= {_normalize(a) for a in (alias_index or {}).get(_normalize(name), [])}
        best = max((_near_score(norm, c) for c in candidates if c), default=0.0)
        if best > 0:
            scored.append((-best, name))
    scored.sort()
    return [name for _score, name in scored[:5]]


def _index_examples(dataset_id: str, limit: int = 4) -> List[str]:
    """A few of the most frequent values the dataset's index holds — what a
    refusal shows so the person can see what this dataset is about."""
    rows = sorted(_indexed_values(dataset_id), key=lambda r: -_num(r.get("freq")))
    out: List[str] = []
    seen: set = set()
    for row in rows:
        value = str(row.get("value_text") or "")
        if value and value not in seen:
            seen.add(value)
            out.append(value)
        if len(out) >= limit:
            break
    return out


def ask(question: str, limit: int = 50, choices: Optional[Dict[str, str]] = None,
        frame: Optional[Dict[str, Any]] = None, actor: Optional[str] = None,
        role: str = "Viewer", principal: Optional[str] = None) -> Dict[str, Any]:
    """Deterministic NL -> SQL via the DLM — no LLM.

    `choices` pins an ambiguous slot the user resolved ({"metric": name} or
    {"dimension": column}); `frame` is the previous answer's frame, inherited by
    a follow-up for every slot the new question does not mention. `principal`
    is the identity an Engine-backed answer's statement runs under (the actor,
    when given); every answer carries its evidence."""
    if actor and _RETIREMENT_SERVING.get() is None:
        return _with_serving_identity(actor, role, lambda: ask(question, limit, choices, frame,
                                                              role=role, principal=actor))
    principal = principal or actor
    t0 = _time_mod.monotonic()
    ensure_tables()
    choices = dict(choices or {})
    original_question = question
    if re.match(r"^\s*(select|with|insert|update|delete|drop|alter|create|truncate|merge|grant)\b", question, re.I):
        return {"ok": False, "reason": "out_of_scope", "datasets": _dataset_names(),
                "hint": "That is SQL. Run it in SQL Lab; Chat answers questions in plain language.",
                "duration_ms": round((_time_mod.monotonic() - t0) * 1000, 1)}
    routed = route(question, limit=1)
    # A request to redraw the answer counts as a follow-up even with none of
    # the connectives or pronouns `_FOLLOW_UP_RE` looks for: it is asking for
    # the same data in a different shape, so the conversation's dataset is the
    # answer and the router's opinion about its wording is not.
    redraw = _asks_only_to_redraw(question)
    # A follow-up cue continues the conversation; it does not overrule a router
    # that named a different dataset.
    #
    # `_FOLLOW_UP_RE` matches "that", "those", "these", "it" and "them"
    # anywhere in a sentence, which is weak evidence of continuity and was
    # enough to pin the answer to the previous dataset. "energy consumption by
    # country and how it varies", asked after a question about COVID, was
    # answered from the COVID dataset -- the router had scored the energy
    # dataset outright and a mid-sentence pronoun discarded that. Answering one
    # dataset's question from another is the same failure as answering with the
    # wrong measure, one level up.
    #
    # So the cue only decides when the router has no competing opinion: it
    # found nothing, or it agrees with the conversation. A redraw stays a
    # follow-up whatever the router thinks, because "show that as a bar chart"
    # is explicitly about the answer already on screen.
    continues = bool(_FOLLOW_UP_RE.search(question)) or redraw
    router_elsewhere = bool(routed) and str(routed[0]["dataset_id"]) != str((frame or {}).get("dataset_id"))
    follow_up = bool(frame and frame.get("dataset_id")) and (
        not routed or str(routed[0]["dataset_id"]) == str(frame["dataset_id"])
        or redraw or (continues and not router_elsewhere))
    if not routed and not follow_up:
        # A vague-but-answerable question ("what is current usage", "how are we
        # doing") names nothing the router can score. It is still answerable
        # against a dataset's own defaults — but only when there is exactly one
        # dataset to mean. Two or more is a question, not a guess.
        if choices.get("dataset"):
            routed = [{"dataset_id": str(choices["dataset"]), "score": 0.0}]
        elif classes._VAGUE.search(question):
            compiled = _compiled_datasets()
            if len(compiled) == 1:
                routed = [{"dataset_id": compiled[0]["dataset_id"], "score": 0.0}]
            elif len(compiled) > 1:
                return _clarify("dataset", "Which dataset did you mean?",
                                [{"id": str(d["dataset_id"]), "label": str(d["name"]),
                                  "description": ""} for d in compiled[:8]],
                                original_question, choices, "", {}, t0)
        if not routed:
            if not _vocabulary_hit(question):
                return {"ok": False, "reason": "out_of_scope", "datasets": _dataset_names(),
                        "duration_ms": round((_time_mod.monotonic() - t0) * 1000, 1)}
            return {"ok": False, "reason": "no_dataset"}
    # Same rule as above, so the dataset that answers is the dataset the
    # follow-up decision was made about: a cue cannot pin the answer to the
    # conversation while the router is pointing somewhere else.
    dataset_id = (str(frame["dataset_id"])
                  if (follow_up and (not routed or redraw or (continues and not router_elsewhere)))
                  else str(routed[0]["dataset_id"]))
    routed_entry = routed[0] if routed and str(routed[0]["dataset_id"]) == dataset_id else {"dataset_id": dataset_id, "score": 1.0}
    ds = _dataset_by_id(dataset_id)
    if not ds:
        return {"ok": False, "reason": "dataset_not_found"}

    database = ds.get("database_name") or _metadata_database()
    schema = ds.get("schema_name") or "public"
    fact = ds.get("table_name") or ds.get("fact_table")
    if not fact:
        return {"ok": False, "reason": "no_fact_table"}
    date_column = ds.get("date_column")
    columns = _with_engine_column_types(ds, ds.get("columns") or [])
    metrics = ds.get("metrics") or []
    dims = [c for c in columns if c.get("is_dimension")]

    # per-dataset curated context: aliases, default metric, hidden items
    spec = _effective_spec(dataset_id)
    m_alias = _alias_index(spec, "metrics")
    d_alias = _alias_index(spec, "dimensions")
    _mspec, _dspec = spec.get("metrics") or {}, spec.get("dimensions") or {}
    # A column the dataset marks `is_metric` is a measure whether or not anyone
    # wrote a named metric over it. Without this the router could only choose
    # among named metrics, so a question naming a real measure column matched
    # nothing and fell through to an unrelated metric: "total deaths by
    # country" over a dataset with `total_deaths` declared but unnamed answered
    # `COUNT(DISTINCT country)`, confidently and wrongly. Summing is the right
    # default for an undeclared measure, and a named metric over the same
    # column always wins because it is added first and matched by name.
    metrics = list(metrics) + _implicit_measures(columns, metrics)
    metrics = [m for m in metrics
               if not _mspec.get(m.get("name") or m.get("metric_name"), {}).get("hidden")]
    dims = [d for d in dims
            if not _dspec.get(d.get("column_name") or d.get("name"), {}).get("hidden")]
    if (spec.get("derived_from") or {}).get("source") == "engine_statistics":
        # The statistics, not the column's spelling, say what can be grouped by:
        # a near-unique or free-text column is dropped even if the dataset calls
        # it a dimension, and a column the record shows is low-cardinality is
        # added even if the dataset does not.
        dims = [d for d in dims if (d.get("column_name") or d.get("name")) in _dspec]
        known = {d.get("column_name") or d.get("name") for d in dims}
        dims += [c for c in columns
                 if (c.get("column_name") or c.get("name")) in _dspec
                 and (c.get("column_name") or c.get("name")) not in known
                 and not _dspec.get(c.get("column_name") or c.get("name"), {}).get("hidden")]
    # The time dimension the statistics found, when the dataset never named one.
    time_spec = spec.get("time") if isinstance(spec.get("time"), dict) else None
    if not date_column and time_spec and time_spec.get("column"):
        date_column = time_spec["column"]

    question = _fuzzy_question(question, _dataset_vocabulary(metrics, dims, m_alias, d_alias))
    qset = set(_tokenize(_strip_scope_phrases(
        _strip_presentation_phrases(_strip_time_phrases(question)))))

    # 1) entity filters from the value index (e.g. "india" -> country='India').
    #    A value that lives in more than one column is a question, not a guess.
    ambiguous: List[Dict[str, Any]] = []
    consumed: set = set()
    unapplied: List[Dict[str, Any]] = []
    filters = _resolve_entity_filters(dataset_id, question, choices=choices, ambiguous=ambiguous,
                                      matched=consumed, unapplied=unapplied)
    if ambiguous:
        amb = ambiguous[0]
        cols = amb["columns"]
        prompt = f'"{amb["value"]}" is ' + ", ".join(f"a {c}" for c in cols[:-1]) + f" and a {cols[-1]} — which did you mean?"
        return _clarify("value", prompt,
                        [{"id": c, "label": f"{c} = {amb['value']}", "description": ""} for c in cols],
                        original_question, dict(choices, value_phrase=amb["value"].lower()), dataset_id, ds, t0)
    if follow_up and frame and frame.get("filters"):
        carried = [f for f in frame["filters"] if isinstance(f, dict) and f.get("column")
                   and not any(n.get("column") == f.get("column") for n in filters)]
        filters = carried + filters
    consumed |= {_normalize(f.get("value")) for f in filters if f.get("value")}

    # 1b) words that look like a filter but resolved to nothing ("desktop users
    #     in finance") are never dropped silently. A near miss of an indexed
    #     value is a question with the closest values as options; a word with
    #     nothing close is left out and the answer says so. A choice pins
    #     either a "column=value" filter or "skip".
    notes: List[str] = []
    for extra_value in unapplied:
        applied = [str(f.get("value")) for f in filters if f.get("column") in extra_value["columns"]]
        notes.append(f'"{extra_value["value"]}" is a second {" / ".join(extra_value["columns"])} value; '
                     f'one value per dimension is applied ({", ".join(applied)}).')
    dim_names = [d.get("column_name") or d.get("name") for d in dims if d.get("column_name") or d.get("name")]
    metric_name_tokens: set = set()
    for m in metrics:
        metric_name_tokens |= _name_tokens(m.get("name") or m.get("metric_name") or "", m_alias)
    metric_name_tokens -= _GENERIC_METRIC_TOKENS
    vocabulary = _dataset_vocabulary(metrics, dims, m_alias, d_alias) | set(_tokenize(ds.get("dataset_name") or ds.get("name") or ""))
    for c in columns:
        vocabulary |= set(_tokenize(c.get("column_name") or c.get("name") or ""))
    pinned_phrase = str(choices.get("value_phrase") or "").lower()
    pinned_value = str(choices.get("value") or "")
    for term in _unresolved_terms(
            _strip_scope_phrases(_strip_presentation_phrases(_strip_time_phrases(question))),
            consumed, vocabulary, metric_name_tokens, grammar=classes.GRAMMAR_WORDS):
        if term.lower() == pinned_phrase and pinned_value:
            if pinned_value == "skip":
                notes.append(f'"{term}" was left out of the answer.')
            elif "=" in pinned_value:
                col, val = pinned_value.split("=", 1)
                if col and val and not any(f.get("column") == col for f in filters):
                    filters.append({"column": col, "value": val, "element_key": None})
            continue
        # A word the dataset cannot place is never dropped into a note and
        # answered around: the answer would be a different question's answer.
        # The nearest indexed values are offered; failing those, the measures
        # and dimensions it might have meant; failing those, the question is
        # refused with the closest question this dataset can answer.
        near = _near_values(dataset_id, term)
        if near:
            options = [{"id": f"{_hit_column(h)}={h.get('key_value') or h.get('value')}",
                        "label": f"{_hit_column(h)} = {h.get('value') or h.get('key_value')}", "description": ""}
                       for h in near]
            options.append({"id": "skip", "label": f'Leave "{term}" out', "description": ""})
            closest = ", ".join(str(h.get("value") or h.get("key_value")) for h in near[:3])
            scope = f" of {', '.join(dim_names)}" if dim_names else ""
            return _clarify("value", f'"{term}" is not a value{scope} — did you mean {closest}?',
                            options, original_question, dict(choices, value_phrase=term.lower()),
                            dataset_id, ds, t0)
        measure_options = _near_names(term, [m.get("name") or m.get("metric_name") for m in metrics],
                                      m_alias)
        if measure_options:
            return _clarify("metric",
                            f'"{term}" is not a measure of {_dataset_label(ds)} — '
                            f'did you mean {", ".join(measure_options)}?',
                            [{"id": name, "label": name, "description": ""} for name in measure_options],
                            original_question, choices, dataset_id, ds, t0)
        dimension_options = _near_names(term, dim_names, d_alias)
        if dimension_options:
            return _clarify("dimension",
                            f'"{term}" is not a dimension of {_dataset_label(ds)} — '
                            f'did you mean {", ".join(dimension_options)}?',
                            [{"id": name, "label": name, "description": ""} for name in dimension_options],
                            original_question, choices, dataset_id, ds, t0)
        sample = _index_examples(dataset_id, limit=4)
        vocabulary_gaps.record(dataset_id, term, original_question, actor or principal)
        return _unanswerable(dataset_id, ds, original_question, t0,
                             why=f'"{term}" is not a value, a measure or a dimension of '
                                 f'{_dataset_label(ds)}.',
                             closest=_closest_questions(spec, dim_names, metrics),
                             examples=sample)

    # 2) metric — curated aliases + default metric; generic quantifier words
    #    ignored, and so is a breakdown that names a dimension outright: the
    #    words after "by" say how to split the answer, not what to measure.
    #    A tie between named metrics is a question for the user, not a coin flip.
    ranked = _rank_metrics(
        qset - _grouping_only_tokens(question, dims, metrics, m_alias), metrics, m_alias)
    top_score = ranked[0][1] if ranked else 0
    pinned = choices.get("metric")
    metric = None
    if pinned:
        metric = next((m for m in metrics if (m.get("name") or m.get("metric_name")) == pinned), None)
    if metric is None and top_score > 0:
        tied = [m for m, sc in ranked if sc == top_score]
        if len(tied) > 1:
            return _clarify("metric", "Which measure did you mean?",
                            [{"id": m.get("name") or m.get("metric_name"), "label": m.get("name") or m.get("metric_name"),
                              "description": m.get("expression") or ""} for m in tied],
                            original_question, choices, dataset_id, ds, t0)
        metric = tied[0]
    if metric is None and follow_up and frame and frame.get("metric"):
        metric = next((m for m in metrics if (m.get("name") or m.get("metric_name")) == frame["metric"]), None)
    if metric is None and top_score == 0 and not pinned:
        # Nothing in the question named a measure, and the default is about to
        # answer it. That is right for "what is the total", where the question
        # names no measure because it wants the headline one — and wrong for
        # "churn by region" over a dataset of revenue and orders, where the
        # question named a measure this dataset does not have. The default
        # would answer a question nobody asked. The words that look like a
        # filter are already checked above; this is the one at the head of the
        # sentence, which no shape there examines.
        for term in _unplaced_content_words(
                _strip_scope_phrases(_strip_presentation_phrases(_strip_time_phrases(question))),
                vocabulary, consumed, grammar=classes.GRAMMAR_WORDS):
            options = _near_names(term, [m.get("name") or m.get("metric_name") for m in metrics], m_alias)
            if options:
                return _clarify("metric",
                                f'"{term}" is not a measure of {_dataset_label(ds)} — '
                                f'did you mean {", ".join(options)}?',
                                [{"id": name, "label": name, "description": ""} for name in options],
                                original_question, choices, dataset_id, ds, t0)
            # The word is the curation this dataset is missing, and a reader
            # just supplied it in a real question. Noted so the vocabulary
            # queue is driven by demand rather than modelled in advance.
            # `actor` is None on the re-entered call: `ask` installs the
            # identity as serving state and forwards it as `principal`, so the
            # asker's name is there rather than here.
            vocabulary_gaps.record(dataset_id, term, original_question, actor or principal)
            return _unanswerable(dataset_id, ds, original_question, t0,
                                 why=f'"{term}" is not a measure, a dimension or a value of '
                                     f'{_dataset_label(ds)}.',
                                 closest=_closest_questions(spec, dim_names, metrics),
                                 examples=_index_examples(dataset_id, limit=4))
    if metric is None and not spec.get("default_metric"):
        # The question named no measure and the statistics did not identify one
        # as this dataset's subject. There is nothing left to answer it with
        # except an arbitrary pick, which is the thing the derived headline
        # exists to remove -- so ask, the way a tie between named measures asks.
        additive = [m for m in metrics
                    if (m.get("expression") or "").upper().strip() not in ("COUNT(*)", "COUNT(1)")
                    and "DISTINCT" not in (m.get("expression") or "").upper()]
        if len(additive) > 1:
            return _clarify("metric", "Which measure did you mean?",
                            [{"id": m.get("name") or m.get("metric_name"),
                              "label": m.get("name") or m.get("metric_name"),
                              "description": m.get("expression") or ""} for m in additive],
                            original_question, choices, dataset_id, ds, t0)
    if metric is None:
        metric = _match_metric(qset, metrics, m_alias, spec.get("default_metric"))

    # 3) group-by dimension ("... by country") — several matches is a question too
    #    A "by" phrase that names the measure ("top 5 countries by users") is an
    #    ordering, and the dimension is the one named elsewhere in the question.
    candidates = _group_by_candidates(question, dims, d_alias, metrics, m_alias)
    if choices.get("dimension") and choices["dimension"] in candidates:
        group_col = choices["dimension"]
    elif len(candidates) > 1:
        return _clarify("dimension", "Break it down by which one?",
                        [{"id": c, "label": c, "description": ""} for c in candidates],
                        original_question, choices, dataset_id, ds, t0)
    else:
        group_col = candidates[0] if candidates else None
    metric_words = {t for t in _tokenize(question)
                    if t in metric_name_tokens or _stem(t) in metric_name_tokens}

    # 3b) ranking — "top 10", "bottom 5", "lowest 3", a bare "top", or a
    #     superlative ("which country has the most") — sets the order and the
    #     row limit and, with no explicit "by <dim>", groups by the dimension
    #     named in the question.
    top_n = None
    mtop = re.search(r"\b(?:top|bottom|highest|lowest|largest|smallest|biggest|fewest)\s+(\d+)\b", question, re.I)
    if mtop:
        top_n = int(mtop.group(1))
    elif re.search(r"\b(?:top|bottom)\b", question, re.I):
        top_n = 10  # "top models" without a number → default 10
    # Superlative → top 1 ("which country has the most", "highest scoring model")
    if not top_n and re.search(r"\b(which|what)\b.*\b(most|highest|largest|biggest|greatest|lowest|least|fewest|smallest)\b", question, re.I):
        top_n = 1
    if top_n:
        if not group_col:
            group_col = _match_any_dim(question, dims, d_alias, exclude=metric_words)
            if not group_col:
                # The dimension a question names can also be a word of some
                # metric's name. "model" is the model_name dimension and also
                # a word of "Models Tracked" (COUNT(model_name)), so excluding
                # it left "which model has the highest arena elo" with nothing
                # to group by and the answer was MAX(arena_elo) — 1402.0, the
                # number, when the question asked which model.
                #
                # The exclusion earns its place on "top 5 countries by users",
                # where it stops the measure being read as the dimension, and
                # it still runs first. This only reaches for a dimension where
                # it left none at all, so a ranking that found one keeps it.
                group_col = _match_any_dim(question, dims, d_alias)
    # If "by <metric>" was parsed but didn't match a dimension, also try
    # matching a dimension anywhere in the question (e.g. "top models by ELO")
    # "across" is a grouping cue in "deaths across countries" and a SCOPE cue
    # in "deaths across the world" — the first asks for a row per country, the
    # second asks for one number. Reading both as grouping answered "total
    # number of covid deaths across the world" with fifty rows titled "Deaths
    # by country", and then offered to narrow it down to a top 10.
    #
    # So a whole-population phrase cancels the cue. These say "all of it",
    # never "one per": the world and the globe as places rather than columns,
    # and the adverbs that mean the same.
    wanted_groupby = bool(_GROUPING_CUE_RE.search(question))
    if wanted_groupby and _asks_for_the_whole(question):
        wanted_groupby = False
    if not group_col and wanted_groupby:
        group_col = _match_any_dim(question, dims, d_alias, exclude=metric_words)
    if not group_col and follow_up and frame and frame.get("group_col") and not wanted_groupby:
        group_col = frame["group_col"] if any((d.get("column_name") or d.get("name")) == frame["group_col"] for d in dims) else None
    if not top_n and follow_up and frame and frame.get("top_n"):
        top_n = frame["top_n"]
    sort_asc = bool(re.search(r"\b(lowest|least|fewest|smallest|bottom)\b", question, re.I)) or bool(
        follow_up and frame and frame.get("sort_asc") and not re.search(r"\b(highest|most|largest|top)\b", question, re.I))
    # "lowest latency platform" / "highest error region": a superlative with a
    # dimension in the sentence is a top-1 over that dimension.
    if not group_col and not top_n and re.search(r"\b(lowest|least|fewest|smallest|highest|most|largest|biggest|greatest)\b", question, re.I):
        group_col = _match_any_dim(question, dims, d_alias, exclude=metric_words)
        if group_col:
            top_n = 1
    limit_n = top_n or limit

    # The user asked for a breakdown and got none: say what the phrase hit — a
    # column of the dataset that is not one of its dimensions ("by locale"),
    # or nothing at all — and what the dimensions are.
    # Which question class this is. A derived class — a period comparison, a
    # share, a ratio, a ranking inside each group, an existence count, or a
    # vague question answered against the spec's defaults — is composed below
    # from two or three base results rather than a SQL shape of its own, and
    # it accounts for the grammar ("per", "in each", "vs last month") that
    # would otherwise read as an unmatched breakdown.
    derived_intent = classes.detect_derived(
        question,
        has_time=bool(date_column),
        dimensions=dim_names,
        measures=[m.get("name") or m.get("metric_name") for m in metrics],
        has_group=bool(group_col),
        explicit_metric=bool(top_score > 0),
        explicit_period=bool(_extract_year(question) or _extract_relative_time(question)))

    # "by month" / "by year" is a trend over the time dimension, not a missing
    # breakdown; it is resolved below rather than asked about here.
    wants_trend = bool(classes._TREND.search(question)) and bool(date_column)
    if wanted_groupby and not group_col and derived_intent is None and not wants_trend:
        by_column = _column_named_by(_by_phrase(question), columns)
        label = _dataset_label(ds)
        if dim_names:
            why = (f"{by_column} is a column of {label} but not one of its dimensions"
                   if by_column and by_column not in dim_names
                   else f"No dimension of {label} matches the requested breakdown")
            return _clarify("dimension", f"{why} — break it down by which one?",
                            [{"id": name, "label": name, "description": ""} for name in dim_names],
                            original_question, choices, dataset_id, ds, t0)
        return _unanswerable(dataset_id, ds, original_question, t0,
                             why=f"{label} has no dimensions to break a measure down by.",
                             closest=_closest_questions(spec, dim_names, metrics))

    # 4) year filter, optionally narrowed to a named month ("July 2026")
    year = _extract_year(question)
    month = _extract_month(question) if year else None

    # 4-rel) relative time filter ("last 7 days", "this month", "yesterday")
    relative_time = _extract_relative_time(question) if not year else None
    if relative_time and not date_column:
        relative_time = None  # dataset has no date column — can't filter by time
    if not year and not relative_time and follow_up and frame:
        year = frame.get("year") or None
        relative_time = None if year else (frame.get("relative_time") or None)

    # 4a) if the requested year spans the dataset's ENTIRE date range, the filter
    #     is a no-op — e.g. a single-year dataset (2026-only) asked "... in 2026".
    #     Drop it (zero DB trip via the cached range) so the answer serves from
    #     precomputed context instead of a full live scan.
    if year and not month:
        _dlo, _dhi = _dataset_year_bounds(dataset_id)
        if _dlo is not None and _dhi is not None and _dlo == _dhi == year:
            year = None

    # 4b) if the requested year is beyond where this metric actually has data
    #     (for these entity filters), answer with the latest available year and
    #     say so, instead of returning an empty result for a future/missing year.
    metric_name = (metric or {}).get("name") or "Count"
    year_shifted = False
    if year and metric:
        lo, hi = _cell_year_bounds(dataset_id, metric_name, date_column, filters)
        if lo is None:
            lo, hi = _metric_year_bounds(database, schema, fact, date_column, metric, columns, filters)
        if hi is not None and year > hi:
            notes.append(f"No data for {year} yet — showing the latest available ({hi}) for {metric_name}.")
            year, year_shifted = hi, True
        elif lo is not None and year < lo:
            notes.append(f"No data for {year} — {metric_name} data starts in {lo}; showing {lo}.")
            year, year_shifted = lo, True
    note = " ".join(notes) or None

    # 5) trend detection — "trend over time" / "by year" → time-series line.
    #    The series is at the grain the dataset's time dimension actually has;
    #    a question that asked for a coarser one is answered at that grain and
    #    told so, rather than being given a differently-grained number.
    is_trend = bool(classes._TREND.search(question))
    time_group = None
    if is_trend and date_column and not group_col:
        time_group = date_column
        year = None  # don't filter by year when showing trend
        grain = (time_spec or {}).get("grain") or "day"
        asked = ("year" if re.search(r"\b(?:by\s+year|yearly|over\s+the\s+years)\b", question, re.I)
                 else "month" if re.search(r"\b(?:by\s+month|monthly)\b", question, re.I)
                 else "week" if re.search(r"\b(?:by\s+week|weekly)\b", question, re.I) else None)
        if asked and asked != grain:
            notes.append(f"{date_column} is recorded by {grain}, so the series is by {grain}.")
            note = " ".join(notes) or None
    month_period = f"{year}-{month:02d}" if (year and month) else None

    group_cols = _group_cols(group_col)
    metric_expr = (metric or {}).get("expression") or "COUNT(*)"
    native_lookup: Dict[str, bool] = {}

    def _native() -> bool:
        """Whether the dataset's catalog is a registered native catalog — looked
        up once per question, and only when the answer needs it."""
        if "native" not in native_lookup:
            native_lookup["native"] = bool(_native_catalog(database))
        return native_lookup["native"]

    # A dataset bound to an Engine table by id is Engine-backed outright; a
    # dataset over a native catalog is Engine-backed once its table id resolves.
    # The PostgreSQL-free runtime serves compiled context and keeps the legacy
    # behaviour for datasets without a binding.
    # A dataset bound to an Engine table by id is Engine-backed outright; one
    # over a native catalog is Engine-backed once its table id resolves. The
    # second case used to be skipped under the PostgreSQL-free runtime, on the
    # grounds that a dataset without an explicit binding kept legacy behaviour.
    # There is no legacy behaviour left to keep: every dataset here carries
    # `source: null` and a catalog name, so skipping the lookup left them all
    # unbound and every question fell through to the retired warehouse, which
    # answered "Metadata database is not configured". The lookup resolves
    # through the Engine either way.
    if datasets_svc.source_binding(ds.get("source")):
        binding = _engine_binding(ds)
    else:
        binding = _engine_binding(ds, native=_native())

    # The slot set one statement answers. A derived class (a comparison, a
    # share, a ratio) runs the same resolver twice with two of these rather
    # than writing a second SQL shape, so every number in a composed answer
    # comes from a statement with its own evidence.
    base_slots: Dict[str, Any] = {
        "metric": metric, "metric_name": metric_name, "metric_expr": metric_expr,
        "group_cols": group_cols, "group_col": group_col, "time_group": time_group,
        "filters": filters, "year": year, "month": month, "relative_time": relative_time,
        "window": None, "top_n": top_n, "limit_n": limit_n, "sort_asc": sort_asc,
    }

    def _statement(dialect: dialects.Dialect, ranked: bool = True,
                   slots: Optional[Dict[str, Any]] = None) -> str:
        """The statement for one slot set in one dialect — what runs on the
        live path and, for a context answer, what would have."""
        s = slots or base_slots
        window = s.get("window")
        month_window = window or (_time_window(s["year"], None, s["month"])
                                  if (s["year"] and s["month"]) else None)
        relative_window = _time_window(None, s["relative_time"]) if s["relative_time"] else None
        return dialects.assemble(
            dialect, schema=schema, fact=fact, metric_expr=s["metric_expr"],
            metric_name=s["metric_name"], group_cols=s["group_cols"], time_group=s["time_group"],
            filters=s["filters"], columns=columns, date_column=date_column,
            year=s["year"] or (int(str(window[0])[:4]) if window else None),
            month_window=month_window, relative_time=s["relative_time"],
            relative_window=relative_window, limit_n=s["limit_n"], sort_asc=s["sort_asc"],
            ranked=ranked,
            # The dataset's own predicates. They say which rows belong to this
            # dataset at all -- a published dimension usually mixes members
            # with totals, and the aggregates are only separable by a column
            # that is null for them -- so they hold for every question and for
            # the cube shape alike.
            row_filters=_row_filters(ds))

    def _finish(served: Dict[str, Any]) -> Dict[str, Any]:
        """Every answer leaves through here: the ranking title, the notes the
        question earned, the frame a follow-up inherits, the timing, and the
        evidence — what ran (or would have), against which source at which
        version, on which lane, and how to reproduce it live."""
        served["title"] = _ranked_title(served.get("title") or metric_name, metric_name, group_col, top_n, sort_asc)
        if note:
            served["note"] = f"{served['note']} {note}" if served.get("note") else note
        served["frame"] = _frame(dataset_id, metric_name, group_col, filters, year, relative_time, top_n, sort_asc)
        served["duration_ms"] = round((_time_mod.monotonic() - t0) * 1000, 1)
        if served.get("ok") and "evidence" not in served:
            served["evidence"] = _warehouse_evidence(
                dataset_id, ds, database, schema, fact, served, _statement(dialects.POSTGRESQL))
        evidence = served.get("evidence")
        # A warehouse live answer is run by the client, which fills its elapsed
        # and rows; every other lane is complete when it leaves here.
        client_runs = bool(evidence) and evidence["lane"] == "live" and not evidence.get("reproduce", {}).get("engine")
        if evidence and evidence.get("elapsed_ms") is None and not client_runs:
            evidence["elapsed_ms"] = served["duration_ms"]
        return served

    def _serve(slots: Optional[Dict[str, Any]] = None) -> Dict[str, Any]:
        """Answer one slot set: the Engine's knowing path when the dataset is
        Engine-backed, the precomputed cells when it is not, and a live
        statement when neither covers it."""
        s = slots or base_slots
        s_metric, s_name, s_expr = s["metric"], s["metric_name"], s["metric_expr"]
        s_groups, s_group = s["group_cols"], s["group_col"]
        s_time, s_filters = s["time_group"], s["filters"]
        s_year, s_month, s_relative = s["year"], s["month"], s["relative_time"]
        s_top, s_limit, s_asc = s["top_n"], s["limit_n"], s["sort_asc"]
        window = s.get("window")

        # ── Engine-backed: the Engine's knowing path is answer-from-context ──
        # One statement; the planner answers a covered question from the cube or
        # the statistics (`execution.mode = "context"`), the result cache from a
        # previous run (`cache`), or reads the rows (`distributed`/`coordinator`).
        # The DLM labels the answer from the Engine's word, never from its own
        # scoring, and no warehouse cell is consulted.
        if binding:
            return _answer_on_engine(
                dataset_id, ds, binding, spec, s_metric, s_name, s_expr, s_groups, s_time,
                s_filters, s_year, s_month, s_relative, date_column, columns, s_top, s_limit,
                s_asc, routed_entry, principal, role, question, year_shifted,
                lambda dialect, ranked=True: _statement(dialect, ranked, slots=s),
                window=window)

        # ── answer from context (precomputed) — NO database trip ─────────────
        # Totals, single-dimension breakdowns, and single-dimension equality
        # filters are all already in dlm_answers. Only trends/year-slices/
        # combos/relative-time fall through to a live query below.
        if not s_time and not s_year and not s_relative and not window:
            served = _serve_from_context(dataset_id, ds, s_name, s_group, s_top,
                                         s_filters, routed_entry, sort_asc=s_asc)
            if served is not None:
                return served

            # exact combo not materialized → for a non-additive COUNT(DISTINCT)
            # metric, answer approximately from the HLL sketch cuboid (register
            # union, no scan) before falling to a live query.
            if s_metric and _distinct_col((s_metric or {}).get("expression") or ""):
                sketched = _serve_sketch(dataset_id, ds, s_name, s_group, s_top,
                                         s_filters, routed_entry)
                if sketched is not None:
                    return sketched

        # ── time windows and trends from the day cells — still no DB trip ────
        if (s_time or s_year or s_relative) and not window and s_metric and date_column \
                and _metric_agg_type((s_metric or {}).get("expression") or "") == "additive":
            served = _serve_time_window(dataset_id, ds, s_name, s_group, s_filters, date_column,
                                        s_year, s_relative, s_time, question, s_top, s_asc,
                                        round(routed_entry.get("score", 0.0), 3), month=s_month)
            if served is not None:
                return served

        # ── assemble (live query path) ───────────────────────────────────────
        sql = _statement(dialects.POSTGRESQL, slots=s)
        chart_type = "line" if s_time else ("bar" if s_groups else "kpi")
        x_axis = s_time or (s_groups[0] if s_groups else None)
        title = _live_title(s_name, s_time, s_groups, s_filters, s_year, s_month, s_relative,
                            question, year_shifted)

        # A native catalog whose table id could not be resolved is still executed
        # through /sql/engine by the client with the dataset's schema selected;
        # its parser keeps ANSI quotes as part of a relation name, so the
        # statement is handed over already unquoted.
        engine = _native()
        if engine:
            sql = re.sub(r'"([A-Za-z_][A-Za-z0-9_]*)"', r'\1', sql)

        return {
            "ok": True,
            "dataset_id": dataset_id,
            "dataset_name": ds.get("dataset_name") or ds.get("name"),
            "database": database,
            "schema_name": schema,
            "sql": sql,
            "engine": engine,
            "from_context": False,
            "route": "live",
            "chartType": chart_type,
            "xAxis": x_axis,
            "yAxis": s_name,
            "title": title,
            "columns": s_groups + [s_name],
            "filters": s_filters,
            "year": s_year,
            "note": None,
            # what we already know from context — shown instantly while the live
            # query fetches the exact (multi-filter / combo) figure.
            "context_hints": _context_hints(dataset_id, s_name, s_filters),
            "confidence": round(routed_entry.get("score", 0.0), 3),
        }

    # ── derived classes: composed in Python from base results ───────────────
    if derived_intent is not None:
        composed = _compose_derived(
            derived_intent, base_slots, _serve, spec=spec, question=question,
            dims=dims, metrics=metrics, m_alias=m_alias, d_alias=d_alias,
            date_column=date_column, dataset_id=dataset_id, ds=ds, notes=notes)
        if composed is not None:
            if not composed.get("ok", True):
                composed.setdefault("duration_ms",
                                    round((_time_mod.monotonic() - t0) * 1000, 1))
                return composed
            return _finish(composed)

    served = _serve()
    if served.get("ok"):
        served.setdefault("question_class", classes.base_class(
            group_cols=group_cols, filters=filters, time_group=time_group,
            period=(month_period if month else (str(year) if year else None)),
            top_n=top_n, distinct=bool(metric and _distinct_col((metric or {}).get("expression") or ""))))
        served.setdefault("answer", classes.base_sentence(
            served["question_class"], metric=metric_name,
            value=(served.get("rows") or [[None]])[0][-1] if served.get("rows") else None,
            dimension=group_col, filters=filters, rows=served.get("rows"), n=top_n,
            period=(month_period if month else (str(year) if year else None)),
            grain=(spec.get("time") or {}).get("grain") or "period"))
    return _finish(served)



# --------------------------------------------------------------------------- #
# Derived question classes — composed from base results, never a second SQL    #
# shape. Each one runs `serve` with a slot set of its own; the composed answer #
# keeps every base result's evidence, so a percentage can be traced to the two #
# numbers and the two statements behind it.                                    #
# --------------------------------------------------------------------------- #

_COMPARE_UNIT = re.compile(r"\b(?:last|previous|prior)\s+(year|month|quarter|week|day)\b", re.I)


def _with(slots: Dict[str, Any], **overrides) -> Dict[str, Any]:
    out = dict(slots)
    out.update(overrides)
    if "group_cols" in overrides and "group_col" not in overrides:
        out["group_col"] = "|".join(overrides["group_cols"]) or None
    return out


def _compose_evidence(parts: List[Dict[str, Any]], question_class: str) -> Optional[Dict[str, Any]]:
    """One evidence object for a composed answer: the lane every part agrees
    on (the weakest wins — a composition is only as unread as its most-read
    part), and each part's own evidence kept under `composed_of`."""
    evidence = [p.get("evidence") for p in parts if isinstance(p.get("evidence"), dict)]
    if not evidence:
        return None
    order = {"context": 0, "cache": 1, "live": 2}
    lane = max((e.get("lane") or "live" for e in evidence), key=lambda x: order.get(x, 2))
    head = dict(evidence[0])
    head["lane"] = lane
    head["question_class"] = question_class
    head["composed_of"] = evidence
    head["sql"] = "; ".join(e.get("sql") or "" for e in evidence)
    head["reproduce"] = {**(evidence[0].get("reproduce") or {}),
                         "statements": [e.get("reproduce") for e in evidence]}
    head["rows"] = sum(int(e.get("rows") or 0) for e in evidence)
    head["elapsed_ms"] = None
    return head


def _period_for(spec: dict, slots: Dict[str, Any], unit: str) -> Optional[tuple]:
    """`(period, grain)` the comparison is about: the period the question
    named, else the latest period the dataset actually holds at the unit the
    question asked for. Never today's date."""
    time_spec = spec.get("time") if isinstance(spec.get("time"), dict) else {}
    latest = time_spec.get("latest")
    if slots.get("year") and slots.get("month"):
        return f"{slots['year']}-{int(slots['month']):02d}", "month"
    if slots.get("year"):
        return str(slots["year"]), "year"
    if latest is None:
        return None
    grain = "year" if unit == "year" else "month" if unit in ("month", "quarter") else "day"
    text = classes.normalize_period(latest, time_spec.get("grain") or "day")
    width = {"year": 4, "month": 7, "day": 10}[grain]
    if len(text) < width:
        raise ValueError("The dataset does not resolve this period")
    return text[:width], grain


def _compose_derived(intent, base_slots: Dict[str, Any], serve, *, spec: dict, question: str,
                     dims: List[dict], metrics: List[dict], m_alias, d_alias,
                     date_column: Optional[str], dataset_id: str, ds: dict,
                     notes: List[str]) -> Optional[Dict[str, Any]]:
    """The derived class's answer, or None to fall back to the base class when
    the dataset cannot support the reading (no time dimension for a comparison,
    no second measure for a ratio, an unresolvable dimension)."""
    name = intent.name
    time_spec = spec.get("time") if isinstance(spec.get("time"), dict) else {}

    def invalid_period():
        return _unanswerable(
            dataset_id, ds, question, _time_mod.monotonic(),
            why="The dataset has no valid date for this period. Check its time column and refresh the context.",
            closest=[])

    if name in ("comparison_period", "year_over_year"):
        if not date_column:
            return None
        unit_match = _COMPARE_UNIT.search(question)
        unit = "year" if name == "year_over_year" else (unit_match.group(1).lower() if unit_match else "month")
        try:
            resolved = _period_for(spec, base_slots, unit)
            if not resolved:
                return invalid_period()
            period, grain = resolved
            previous = classes.previous_period(period, grain,
                                               years_back=1 if name == "year_over_year" else 0)
            current_window = classes.period_bounds(period, grain)
            previous_window = classes.period_bounds(previous, grain)
            earliest = time_spec.get("min")
            if earliest is not None:
                earliest = classes.normalize_period(earliest, time_spec.get("grain") or "day")
        except ValueError:
            return invalid_period()
        flat = _with(base_slots, group_cols=[], group_col=None, time_group=None, top_n=None)
        current_result = serve(_with(flat, window=current_window,
                                     year=None, month=None, relative_time=None))
        if not current_result.get("ok"):
            return current_result
        previous_result: Dict[str, Any] = {"rows": []}
        if not earliest or previous_window[1] > earliest:
            previous_result = serve(_with(flat, window=previous_window,
                                          year=None, month=None, relative_time=None))
            if not previous_result.get("ok"):
                return previous_result
        composed = classes.compose_comparison(
            current_result, previous_result, metric=base_slots["metric_name"],
            period=classes.period_label(period, grain),
            previous_label=classes.period_label(previous, grain),
            year_over_year=(name == "year_over_year"))
        return _derived_answer(composed, current_result, [current_result, previous_result], ds, dataset_id)

    if name == "share_of_total":
        # A share needs a slice to be a share OF. With no filter and no
        # breakdown the part and the whole are the same statement, and the
        # answer read "Energy consumption is 100.0% of Energy consumption
        # (— of —)" — a tautology wearing a percentage. Falling back to the
        # base class answers the number the question does name.
        if not base_slots["filters"] and not base_slots["group_col"]:
            return None
        part = serve(base_slots)
        if not part.get("ok"):
            return part
        whole = serve(_with(base_slots, filters=[], group_cols=[], group_col=None,
                            time_group=None, top_n=None))
        if not whole.get("ok"):
            return whole
        subject = ", ".join(str(f.get("value")) for f in base_slots["filters"]) or \
            base_slots["metric_name"]
        composed = classes.compose_share(part, whole, metric=base_slots["metric_name"],
                                         subject=subject, group_col=base_slots["group_col"])
        return _derived_answer(composed, part, [part, whole], ds, dataset_id)

    if name == "ratio":
        # "per <dimension>" is a grouping, not a ratio. The resolver already
        # read this very phrase as a breakdown and resolved it, so a measure
        # matching the denominator means only that the measure and the column
        # share a word: with a metric called "Countries tracked"
        # (COUNT(DISTINCT country)), "energy consumption per country" answered
        # "Energy consumption per Countries tracked by country".
        grouped = [d for d in dims
                   if (d.get("column_name") or d.get("name"))
                   in _group_cols(base_slots["group_col"])]
        if grouped and _names_dimension(intent.params["denominator_phrase"], grouped, d_alias):
            return None
        numerator = _metric_for_phrase(intent.params["numerator_phrase"], metrics, m_alias)
        denominator = _metric_for_phrase(intent.params["denominator_phrase"], metrics, m_alias)
        if not numerator or not denominator or numerator is denominator:
            return None
        top = serve(_with(base_slots, metric=numerator,
                          metric_name=numerator.get("name") or numerator.get("metric_name"),
                          metric_expr=numerator.get("expression") or "COUNT(*)", top_n=None))
        if not top.get("ok"):
            return top
        bottom = serve(_with(base_slots, metric=denominator,
                             metric_name=denominator.get("name") or denominator.get("metric_name"),
                             metric_expr=denominator.get("expression") or "COUNT(*)", top_n=None))
        if not bottom.get("ok"):
            return bottom
        composed = classes.compose_ratio(
            top, bottom, numerator_name=numerator.get("name") or numerator.get("metric_name"),
            denominator_name=denominator.get("name") or denominator.get("metric_name"),
            group_col=base_slots["group_col"])
        return _derived_answer(composed, top, [top, bottom], ds, dataset_id)

    if name == "top_n_within":
        outer = _match_any_dim(intent.params["outer_phrase"], dims, d_alias)
        inner = base_slots["group_col"]
        if outer and (not inner or inner == outer):
            # "top 3 country by users in each region" — the dimension named
            # before the "in each" is the one being ranked, not the outer one.
            head = re.sub(r"\b(?:in|for|within)\s+each\s+[\w ]+$", "", question, flags=re.I)
            inner = _match_any_dim(head, [d for d in dims
                                          if (d.get("column_name") or d.get("name")) != outer],
                                   d_alias)
        if not inner or not outer or outer == inner:
            return None
        n = base_slots["top_n"] or 3
        result = serve(_with(base_slots, group_cols=[outer, inner], group_col=f"{outer}|{inner}",
                             top_n=None, limit_n=5000, time_group=None))
        if not result.get("ok"):
            return result
        composed = classes.compose_top_n_within(result, metric=base_slots["metric_name"],
                                                outer=outer, inner=inner, n=n)
        return _derived_answer(composed, result, [result], ds, dataset_id)

    if name == "existence":
        dimension = base_slots["group_col"] or _match_any_dim(intent.params["dimension_phrase"],
                                                              dims, d_alias)
        if not dimension:
            return None
        result = serve(_with(base_slots, group_cols=[dimension], group_col=dimension,
                             top_n=None, limit_n=5000, time_group=None))
        if not result.get("ok"):
            return result
        composed = classes.compose_existence(
            result, metric=base_slots["metric_name"], dimension=dimension,
            comparison=intent.params["comparison"], threshold=intent.params["threshold"],
            as_share=bool(intent.params.get("as_share")))
        return _derived_answer(composed, result, [result], ds, dataset_id)

    if name == "vague_default":
        headline = spec.get("default_metric") or base_slots["metric_name"]
        metric = next((m for m in metrics if (m.get("name") or m.get("metric_name")) == headline), None)
        slots = _with(base_slots, group_cols=[], group_col=None, time_group=None, top_n=None,
                      filters=[], year=None, month=None, relative_time=None)
        if metric:
            slots = _with(slots, metric=metric, metric_name=headline,
                          metric_expr=metric.get("expression") or "COUNT(*)")
        period = None
        if date_column:
            grain = time_spec.get("grain") or "day"
            try:
                period = classes.normalize_period(time_spec.get("latest"), grain)
                slots = _with(slots, window=classes.period_bounds(period, grain))
                period = classes.period_label(period, grain)
            except ValueError:
                return invalid_period()
        result = serve(slots)
        if not result.get("ok"):
            return result
        value = (result.get("rows") or [[None]])[0][-1] if result.get("rows") else None
        composed = {
            "question_class": "vague_default",
            "columns": result.get("columns") or [slots["metric_name"]],
            "rows": result.get("rows") or [],
            "answer": classes.vague_sentence(slots["metric_name"], period, value),
            "chartType": "kpi", "xAxis": None, "yAxis": slots["metric_name"],
            "title": f"{slots['metric_name']}" + (f" — {period}" if period else ""),
            # A vague question is answered against the spec's defaults, and the
            # answer says which defaults those were rather than assuming them
            # silently.
            "note": (f'"{slots["metric_name"]}" is this dataset\'s headline measure'
                     + (f" and {period} is the latest period it holds" if period else "")
                     + "; the question named neither, so the answer uses them."),
        }
        return _derived_answer(composed, result, [result], ds, dataset_id)

    return None


def _derived_answer(composed: Dict[str, Any], head: Dict[str, Any], parts: List[Dict[str, Any]],
                    ds: dict, dataset_id: str) -> Dict[str, Any]:
    """A composed answer wearing the same envelope as a base one: the lane of
    its weakest part, the composed evidence, and the dataset it is about."""
    evidence = _compose_evidence(parts, composed["question_class"])
    lane = (evidence or {}).get("lane") or head.get("route") or "live"
    out = {
        "ok": True,
        "dataset_id": dataset_id,
        "dataset_name": ds.get("dataset_name") or ds.get("name"),
        "database": head.get("database"),
        "schema_name": head.get("schema_name"),
        "sql": (evidence or {}).get("sql") or head.get("sql"),
        "engine": head.get("engine"),
        "executed": True,
        "from_context": lane == "context",
        "route": lane,
        "filters": head.get("filters") or [],
        "year": head.get("year"),
        "note": None,
        "approx": bool(head.get("approx")),
        "confidence": head.get("confidence"),
        **composed,
    }
    if evidence:
        out["evidence"] = evidence
    return out


def _metric_for_phrase(phrase: str, metrics: List[dict], m_alias) -> Optional[dict]:
    """The metric a phrase names, or None when nothing scores. Used by the
    ratio class, where two measures have to be told apart in one sentence."""
    tokens = set(_tokenize(phrase))
    if not tokens:
        return None
    ranked = _rank_metrics(tokens, metrics, m_alias)
    if not ranked or ranked[0][1] <= 0:
        return None
    return ranked[0][0]


def _live_title(metric_name: str, time_group: Optional[str], group_cols: List[str],
                filters: List[Dict[str, Any]], year: Optional[int], month: Optional[int],
                relative_time: Optional[str], question: str, year_shifted: bool) -> str:
    title = metric_name
    if time_group:
        title += " over time"
    elif group_cols:
        title += " by " + " and ".join(group_cols)
    ctx_bits = [f["value"] for f in filters] + ([f"{_MONTH_NAMES[month - 1].title()} {year}" if month else str(year)] if year else [])
    if relative_time:
        rt_m = _RELATIVE_TIME_RE.search(question) or _RELATIVE_NAMED_RE.search(question)
        rt_label = rt_m.group(0).strip() if rt_m else ("today" if _TODAY_RE.search(question) else "yesterday")
        ctx_bits.append(rt_label)
    if ctx_bits:
        title += " — " + ", ".join(str(b) for b in ctx_bits)
    if year_shifted:
        title += " (latest available)"
    return title


# How long an ask waits for the Engine before the statement is cancelled.
# Interactive; a question over a large lake table that misses the cube is a
# scan, and the bound keeps a client that gave up from leaving it running.
_ASK_TIMEOUT_SECONDS = 120
# The widest grouped answer the cube substitution will reduce in the API. An
# answer broader than this is past what the ask path renders anyway, so the
# statement as written is run instead of a wide result being reduced here.
_ASK_REWRITE_ROW_CAP = 5_000
# The Engine settings that force a live read: no answer from the statistics
# or the cube, no cached result. What an answer's `reproduce` block carries.
REPRODUCE_SETTINGS = {"use_statistics": False, "result_cache": False}
# A reproduced warehouse statement is the answer's own statement, which the
# DLM bounds by LIMIT; the cap is a guard against a hand-edited one.
_REPRODUCE_MAX_ROWS = 5000


def _engine_settings(spec: dict, metric: Optional[dict], metric_name: str) -> Dict[str, Any]:
    """The per-statement settings the DLM chooses: the result cache per the
    dataset's freshness policy, `approximate` only for a metric the spec marks
    approximate (a `count_distinct` measure, by default), statistics always on
    — the knowing path is the point."""
    settings: Dict[str, Any] = {"result_cache": (spec.get("freshness_policy") or "cached") != "live",
                                "use_statistics": True}
    entry = (spec.get("metrics") or {}).get(metric_name) or {}
    if metric and entry.get("approximate") and _distinct_col((metric or {}).get("expression") or ""):
        settings["approximate"] = True
    return settings


def _engine_lane(record: Optional[dict]) -> str:
    """`context` | `cache` | `live` from the Engine's `execution.mode` — the
    Engine's word on whether the rows were read."""
    mode = ((record or {}).get("execution") or {}).get("mode")
    if mode == "context":
        return "context"
    if mode == "cache":
        return "cache"
    return "live"


def _engine_principal(principal: Optional[str], role: str) -> tuple:
    """Who an Engine-backed answer's statement runs as. A caller who can submit
    statements runs as themselves; a viewer's question over a dataset they can
    read runs as the platform service principal, as the build's reads do."""
    if principal and role in ("Analyst", "Editor", "Admin"):
        return principal, role
    return _SERVICE_ACTOR, "Analyst"


def _engine_rows(result: dict) -> tuple:
    raw_columns = result.get("columns") or []
    columns = [c.get("name", "") if isinstance(c, dict) else str(c) for c in raw_columns]
    rows: List[list] = []
    for row in result.get("data") or result.get("rows") or []:
        if isinstance(row, dict):
            rows.append([row.get(c) for c in columns])
        elif isinstance(row, (list, tuple)):
            rows.append(list(row))
        else:
            rows.append([row])
    return columns, rows


def _engine_evidence(dataset_id: str, ds: dict, binding: dict, sql: str, settings: Dict[str, Any],
                     lane: str, record: Optional[dict], result: Optional[dict], rows: Optional[int],
                     principal: str) -> Dict[str, Any]:
    execution = (record or {}).get("execution") if isinstance(record, dict) else None
    source_version = (execution or {}).get("source_version")
    if source_version is None:
        # A read statement's record names no version; the answer reflects the
        # source as it is now, which is what /version reports.
        version = _engine_version(binding["table_id"])
        source_version = (version or {}).get("source_version")
    return {
        "sql": sql,
        "dataset": {"id": dataset_id, "name": ds.get("dataset_name") or ds.get("name")},
        "source": {"kind": "engine", "table_id": binding["table_id"], "catalog": binding["catalog"],
                   "schema": binding["schema"], "table": binding["table"]},
        "source_version": source_version,
        "lane": lane,
        "execution": execution,
        "settings": settings,
        "principal": principal,
        "query_id": (result or {}).get("id"),
        "elapsed_ms": (result or {}).get("elapsed_ms"),
        "rows": rows,
        "reproduce": {"sql": sql, "database": binding["catalog"], "schema": binding["schema"],
                      "engine": True, "settings": dict(REPRODUCE_SETTINGS)},
    }


def _warehouse_evidence(dataset_id: str, ds: dict, database: str, schema: str, fact: str,
                        served: Dict[str, Any], sql: str) -> Dict[str, Any]:
    """Evidence for a warehouse answer. A context answer reflects the change
    counter the artifact was compiled against; a live answer reflects the
    counter as it is now, read from the warehouse's own statistics view. The
    statement is what would compute the answer either way; the client fills
    elapsed and rows for the live lane once it has run it."""
    from_context = bool(served.get("from_context"))
    lane = "context" if from_context else "live"
    if from_context:
        version = (_artifact_stats(dataset_id) or {}).get("change_counter") or {"kind": "unavailable"}
    else:
        version = _change_counter(database, schema, fact)
    rows = served.get("rows")
    return {
        "sql": sql,
        "dataset": {"id": dataset_id, "name": ds.get("dataset_name") or ds.get("name")},
        "source": {"kind": "warehouse", "database": database, "schema": schema, "table": fact},
        "source_version": version,
        "lane": lane,
        "execution": None,
        "settings": None,
        "query_id": None,
        "elapsed_ms": None,
        "rows": len(rows) if isinstance(rows, list) else None,
        "reproduce": {"sql": sql, "database": database, "schema": schema, "engine": False, "settings": None},
    }


def _answer_on_engine(dataset_id: str, ds: dict, binding: dict, spec: dict, metric: Optional[dict],
                      metric_name: str, metric_expr: str, group_cols: List[str], time_group: Optional[str],
                      filters: List[Dict[str, Any]], year: Optional[int], month: Optional[int],
                      relative_time: Optional[str], date_column: Optional[str], columns: List[dict],
                      top_n: Optional[int], limit_n: int, sort_asc: bool, routed_entry: dict,
                      principal: Optional[str], role: str, question: str, year_shifted: bool,
                      statement, window: Optional[tuple] = None) -> Dict[str, Any]:
    """Run the question as one Engine statement and label the answer from the
    record. A breakdown over dimensions the table's declared shape holds is
    written without `ORDER BY`/`LIMIT` — the exact shape the cube answers,
    bounded by the dimensions' caps — and ranked here; everything else keeps
    its ordering and limit on the statement."""
    from fastapi import HTTPException
    from services.engine_bridge import execute
    engine_meta = (_artifact_stats(dataset_id) or {}).get("engine") or {}
    shape = engine_meta.get("shape") or binding.get("shape") or {}
    declared = {str(d.get("name")) for d in (shape.get("dimensions") or [])
                if isinstance(d, dict) and d.get("name")}
    # An explicit window is a predicate the cube's cells do not carry, so the
    # statement keeps its own ordering and limit rather than being written in
    # the cube's shape.
    ranked = not (group_cols and not time_group and not window
                  and all(c in declared for c in group_cols))
    sql = statement(dialects.ENGINE, ranked=ranked)
    settings = _engine_settings(spec, metric, metric_name)
    # Dropping ORDER BY and LIMIT above is only half of what the cube needs.
    # An AVG is not a cell it holds, so a question like "which surface has the
    # highest average latency" was cube-shaped in every respect except its
    # aggregate and scanned the whole table for it. The same substitution the
    # chart path uses — SUM and COUNT, which the cube does hold, divided here
    # — applies to this statement unchanged.
    #
    # Only where the statement is already cube-shaped, though. A ranking over
    # an axis the shape does not declare cannot be answered from cells at all,
    # and taking its ORDER BY and LIMIT off would ask the Engine for every
    # group so the API could sort them — strictly worse than letting its own
    # TopN do it. An ungrouped aggregate qualifies whatever `ranked` says: it
    # returns one row, so its ordering and limit are no-ops over it.
    cube_shaped = (not ranked) or not (group_cols or time_group)
    rewrite = engine_cube_rewrite.plan(sql) if cube_shaped else None
    issued = rewrite.statement if rewrite is not None else sql
    run_as, run_role = _engine_principal(principal, role)
    dataset_name = ds.get("dataset_name") or ds.get("name")
    chart_type = "line" if time_group else ("bar" if group_cols else "kpi")
    x_axis = time_group or (group_cols[0] if group_cols else None)
    title = _live_title(metric_name, time_group, group_cols, filters, year, month, relative_time,
                        question, year_shifted)
    try:
        result = execute(issued, binding["catalog"], run_as, run_role, binding["schema"] or None,
                         timeout=_ASK_TIMEOUT_SECONDS, settings=settings)
    except HTTPException as error:
        detail = error.detail if isinstance(error.detail, dict) else {"message": str(error.detail)}
        return {
            "ok": False, "reason": "query_failed", "dataset_id": dataset_id, "dataset_name": dataset_name,
            "message": str(detail.get("message") or "Engine query failed"),
            "sql": sql, "engine": True,
            "evidence": _engine_evidence(dataset_id, ds, binding, sql, settings, "live",
                                         detail.get("engine_details"), {"id": detail.get("query_id")},
                                         None, run_as),
        }
    record = result.get("query_details") if isinstance(result.get("query_details"), dict) else None
    lane = _engine_lane(record)
    out_columns, rows = _engine_rows(result)
    if rewrite is not None:
        # The substituted columns are the rewrite's own and must never reach
        # the answer: this reduces them back to the columns the question
        # asked for. A result too wide to reduce here, or one that does not
        # match the shape the rewrite planned, falls back to the statement as
        # written rather than being reported wrongly.
        finished = (engine_cube_rewrite.finish_rows(out_columns, rows, rewrite)
                    if len(rows) <= _ASK_REWRITE_ROW_CAP else None)
        if finished is None:
            result = execute(sql, binding["catalog"], run_as, run_role, binding["schema"] or None,
                             timeout=_ASK_TIMEOUT_SECONDS, settings=settings)
            record = (result.get("query_details")
                      if isinstance(result.get("query_details"), dict) else None)
            lane = _engine_lane(record)
            out_columns, rows = _engine_rows(result)
        else:
            out_columns, rows = finished
    if not ranked:
        sign = 1 if sort_asc else -1
        rows = sorted(rows, key=lambda r: (r[-1] is None, sign * _num(r[-1]) if r[-1] is not None else 0))
        rows = rows[:int(limit_n)]
    approximate = ((record or {}).get("execution") or {}).get("approximate") or []
    return {
        "ok": True,
        "dataset_id": dataset_id,
        "dataset_name": dataset_name,
        "database": binding["catalog"],
        "schema_name": binding["schema"],
        "sql": sql,
        "engine": True,
        "executed": True,
        "from_context": lane == "context",
        "route": lane,
        "chartType": chart_type,
        "xAxis": x_axis,
        "yAxis": metric_name,
        "title": title,
        "columns": out_columns or ([time_group] if time_group else []) + group_cols + [metric_name],
        "rows": rows,
        "filters": filters,
        "year": year,
        "note": None,
        "approx": bool(approximate),
        "confidence": round(routed_entry.get("score", 0.0), 3),
        "evidence": _engine_evidence(dataset_id, ds, binding, sql, settings, lane, record, result,
                                     len(rows), run_as),
    }


def _ranked_title(title: str, metric_name: str, group_col: Optional[str],
                  top_n: Optional[int], sort_asc: bool) -> str:
    """A ranking reads as one: "Users by country" becomes "Top 5 country by
    Users" (or "Bottom 5 …", "Highest …" / "Lowest …" for a single row) whenever
    the question set a limit over a grouping. Any subtitle stays attached."""
    if not top_n or not group_col:
        return title
    head = f"{metric_name} by {' and '.join(_group_cols(group_col))}"
    if not title.startswith(head):
        return title
    if int(top_n) == 1:
        lead = "Lowest" if sort_asc else "Highest"
        return f"{lead} {head}{title[len(head):]}"
    lead = "Bottom" if sort_asc else "Top"
    return f"{lead} {int(top_n)} {' and '.join(_group_cols(group_col))} by {metric_name}{title[len(head):]}"


def _frame(dataset_id: str, metric: str, group_col: Optional[str], filters: List[Dict[str, Any]],
           year: Optional[int], relative_time: Optional[str], top_n: Optional[int], sort_asc: bool) -> Dict[str, Any]:
    """What the answer was about, compact enough for the client to hand back with
    the next question. No SQL, no rows — only the resolved slots."""
    return {"dataset_id": dataset_id, "metric": metric, "group_col": group_col,
            "filters": [{"column": f.get("column"), "value": f.get("value")} for f in filters or []],
            "year": year, "relative_time": relative_time, "top_n": top_n, "sort_asc": bool(sort_asc)}


def _context_hints(dataset_id: str, metric_name: str,
                   filters: List[Dict[str, Any]]) -> List[Dict[str, Any]]:
    """Relevant precomputed slices to surface while a live query runs: the metric's
    grand total and its value for each single-dimension filter (pulled from the
    by-that-dimension breakdown). All in-memory dict hits — no database trip."""
    hints: List[Dict[str, Any]] = []
    total = _context_answer(dataset_id, metric_name, "")
    if total and total.get("rows"):
        try:
            hints.append({"label": f"{metric_name}, overall", "value": total["rows"][0][0]})
        except Exception:
            pass
    for f in filters or []:
        ctx = _context_answer(dataset_id, metric_name, f.get("column"))
        if not ctx:
            continue
        want = _normalize(f.get("value"))
        for r in ctx.get("rows", []):
            if r and _normalize(r[0]) == want:
                hints.append({"label": f"{metric_name} in {f.get('value')}", "value": r[1]})
                break
    return hints


# In-memory answer cache keyed by (dataset_id, metric_name, group_col), one
# precomputed answer per entry, least-recently-used out, bounded by the bytes
# of JSON it holds. Answers are fetched one at a time by key: a curated dataset
# can hold thousands of multi-dimension cuboids (144 MB of JSON on one showcase
# dataset), and loading a dataset's answers whole on the ask path is what
# OOM-killed a 1 GiB API pod. A miss is cached too, so an absent breakdown
# costs one query, not one per question.
_ANSWER_CACHE: "OrderedDict[tuple, Optional[Dict[str, Any]]]" = OrderedDict()
_ANSWER_CACHE_SIZES: Dict[tuple, int] = {}
_ANSWER_CACHE_LIMIT_BYTES = 64 * 1024 * 1024


def _answer_cache_bytes() -> int:
    return sum(_ANSWER_CACHE_SIZES.values())


def _evict_answers(dataset_id: Optional[str] = None) -> int:
    """Drop cached answers — one dataset's, or all. Returns entries dropped."""
    keys = [k for k in _ANSWER_CACHE if dataset_id is None or k[0] == str(dataset_id)]
    for k in keys:
        _ANSWER_CACHE.pop(k, None)
        _ANSWER_CACHE_SIZES.pop(k, None)
    return len(keys)


def _remember_answer(key: tuple, entry: Optional[Dict[str, Any]], size: int) -> None:
    _ANSWER_CACHE[key] = entry
    _ANSWER_CACHE_SIZES[key] = size
    _ANSWER_CACHE.move_to_end(key)
    while _ANSWER_CACHE and _answer_cache_bytes() > _ANSWER_CACHE_LIMIT_BYTES:
        old, _ = _ANSWER_CACHE.popitem(last=False)
        _ANSWER_CACHE_SIZES.pop(old, None)


def _answer_keys(dataset_id: str) -> List[tuple]:
    """(metric_name, group_col) for every precomputed answer — no rows loaded."""
    if _RETIREMENT_SERVING.get() is not None:
        artifact = _serving_artifact(dataset_id) or {}
        return [(row.get("metric_name"), row.get("group_col") or "")
                for row in ((artifact.get("compiled_context") or {}).get("answers") or [])]
    ensure_tables()
    res = meta.query(
        "SELECT metric_name, group_col FROM dlm_answers WHERE dataset_id = @param0",
        [str(dataset_id)])
    return [(r.get("metric_name"), r.get("group_col") or "")
            for r in res.get("rows_objects", res.get("rows", [])) if isinstance(r, dict)]


def _context_answer(dataset_id: str, metric_name: str, group_col: str) -> Optional[Dict[str, Any]]:
    key = (str(dataset_id), metric_name, group_col or "")
    if _RETIREMENT_SERVING.get() is not None:
        artifact = _serving_artifact(key[0]) or {}
        for row in ((artifact.get("compiled_context") or {}).get("answers") or []):
            if row.get("metric_name") == key[1] and (row.get("group_col") or "") == key[2]:
                return {"columns": row.get("columns") or [], "rows": row.get("rows") or []}
        return None
    if key in _ANSWER_CACHE:
        _ANSWER_CACHE.move_to_end(key)
        return _ANSWER_CACHE[key]
    ensure_tables()
    res = meta.query(
        "SELECT columns, rows FROM dlm_answers "
        "WHERE dataset_id = @param0 AND metric_name = @param1 AND group_col = @param2",
        [key[0], key[1], key[2]])
    rows = [r for r in res.get("rows_objects", res.get("rows", [])) if isinstance(r, dict)]
    if not rows:
        _remember_answer(key, None, 0)
        return None
    r = rows[0]
    entry = {"columns": _loads(r.get("columns")) or [], "rows": _loads(r.get("rows")) or []}
    _remember_answer(key, entry, len(r.get("columns") or "") + len(r.get("rows") or ""))
    return entry


# Per-dataset HLL sketch cuboids: {metric_name: {"dims":[...], "cells": {raw-value
# tuple: sparse-registers}}}. Warmed once per dataset, invalidated on regen/save.
_SKETCH_CACHE: Dict[str, Dict[str, dict]] = {}


def _load_sketches(dataset_id: str) -> Dict[str, dict]:
    if _RETIREMENT_SERVING.get() is not None:
        artifact = _serving_artifact(dataset_id) or {}
        rows = ((artifact.get("compiled_context") or {}).get("sketches") or [])
        out: Dict[str, dict] = {}
        for row in rows:
            metric = row.get("metric_name")
            entry = out.setdefault(metric, {"dims": [], "cells": {}})
            if not row.get("cell_key"):
                entry["dims"] = (_loads(row.get("registers")) or {}).get("dims") or []
            else:
                entry["cells"][tuple(_loads(row.get("cell_key")) or [])] = row.get("registers")
        return out
    cached = _SKETCH_CACHE.get(dataset_id)
    if cached is not None:
        return cached
    ensure_tables()
    res = meta.query(
        "SELECT metric_name, cell_key, registers FROM dlm_sketch WHERE dataset_id = @param0",
        [dataset_id])
    out: Dict[str, dict] = {}
    for r in res.get("rows_objects", res.get("rows", [])):
        if not isinstance(r, dict):
            continue
        mn = r.get("metric_name")
        ck = r.get("cell_key")
        reg = r.get("registers")
        m = out.setdefault(mn, {"dims": [], "cells": {}})
        if not ck:                          # header row carries the dim list
            try:
                m["dims"] = (_loads(reg) or {}).get("dims") or []
            except Exception:
                m["dims"] = []
        else:
            try:
                m["cells"][tuple(_loads(ck) or [])] = reg
            except Exception:
                continue
    _SKETCH_CACHE[dataset_id] = out
    return out


# Per-dataset (min_year, max_year) from the precomputed stats_rollup.date_range —
# warmed once, invalidated on regen. Lets ask() tell whether a requested year
# spans the whole dataset (a no-op filter) with ZERO database trip.
_RANGE_CACHE: Dict[str, tuple] = {}


def _dataset_year_bounds(dataset_id: str) -> tuple:
    """(min_year, max_year) for the dataset's date column, read from the compiled
    stats_rollup.date_range — no live query. (None, None) when unknown."""
    if _RETIREMENT_SERVING.get() is not None:
        artifact = _serving_artifact(dataset_id) or {}
        stats = artifact.get("stats_rollup") or {}
        dr = stats.get("date_range") or {}
        def _year(value):
            try:
                return int(value) if isinstance(value, int) else int(str(value)[:4])
            except Exception:
                return None
        return _year(dr.get("min")), _year(dr.get("max"))
    if dataset_id in _RANGE_CACHE:
        return _RANGE_CACHE[dataset_id]
    ensure_tables()
    res = meta.query("SELECT stats_rollup FROM dlm_artifact WHERE dataset_id = @param0", [dataset_id])
    lo = hi = None
    rows = res.get("rows_objects", res.get("rows", []))
    if rows:
        r = rows[0]
        stats = _loads(r.get("stats_rollup") if isinstance(r, dict) else r[0]) or {}
        dr = stats.get("date_range") or {}

        def _yr(v):
            if v is None:
                return None
            try:
                return int(v) if isinstance(v, int) else int(str(v)[:4])
            except Exception:
                return None
        lo, hi = _yr(dr.get("min")), _yr(dr.get("max"))
    _RANGE_CACHE[dataset_id] = (lo, hi)
    return (lo, hi)


# --------------------------------------------------------------------------- #
# freshness scoring + background auto-rebuild                                  #
# --------------------------------------------------------------------------- #

# Rebuild guard. A dataset in _REBUILD_ACTIVE has a build running right now
# and never gets a second one stacked on top; _REBUILD_COMPLETED_AT starts the
# cooldown from the moment the last build finished, so a slow build cannot be
# re-triggered by the sweep while it is still scanning.
_REBUILD_ACTIVE: set = set()
_REBUILD_COMPLETED_AT: Dict[str, float] = {}
_REBUILD_LOCK = threading.Lock()

# Minimum seconds between rebuild attempts for the same dataset. Prevents
# hammering: once a rebuild starts (or recently finished), no new one kicks off.
_REBUILD_COOLDOWN_SECONDS = 300.0  # 5 minutes

# Freshness score below which auto-rebuild triggers.
_STALE_THRESHOLD = 0.5


def invalidate_caches(dataset_id: Optional[str] = None) -> int:
    """Clear in-memory caches. Returns count of datasets cleared."""
    # The banner names every compiled dataset, so one dataset's context moving
    # changes it — there is nothing per-dataset to drop.
    _COVERAGE_CACHE.invalidate()
    if dataset_id:
        ds_id = str(dataset_id)
        cleared = int(_evict_answers(ds_id) > 0)
        _SKETCH_CACHE.pop(ds_id, None)
        _RANGE_CACHE.pop(ds_id, None)
        _SPEC_CACHE.pop(ds_id, None)
        _STATS_CACHE.pop(ds_id, None)
        return cleared
    n = len({k[0] for k in _ANSWER_CACHE})
    _evict_answers()
    _SKETCH_CACHE.clear()
    _RANGE_CACHE.clear()
    _SPEC_CACHE.clear()
    _STATS_CACHE.clear()
    return n


def check_freshness(dataset_id: str, actor: Optional[str] = None,
                    role: str = "Viewer") -> Dict[str, Any]:
    """Compute how fresh a dataset's DLM context is, combining time decay since
    the artifact was built with a data-change signal.

    Which change signal depends on where the dataset lives. An Engine-backed
    dataset compares the source version the artifact recorded against the
    table's current one (`engine_source_version`): the Delta version's
    `identity_sha256` either matches or it does not, so the change is a fact
    rather than an estimate. A warehouse table had no such identity, so it was
    inferred from `pg_stat_user_tables`' own modification counter — a counter
    rather than a scan, which is what made measuring staleness nearly free.
    That path went with PostgreSQL and remains only for a non-retired source.

    Returns a recommendation: use_context / rebuild / no_context."""
    if actor and _RETIREMENT_SERVING.get() is None:
        return _with_serving_identity(actor, role, lambda: check_freshness(dataset_id))
    ensure_tables()

    # 1) load artifact metadata
    if _RETIREMENT_SERVING.get() is not None:
        art = _serving_artifact(str(dataset_id))
    else:
        art = meta.query_one(
            "SELECT built_at, status, stats_rollup, manifest FROM dlm_artifact "
            "WHERE dataset_id = @param0", [str(dataset_id)])
    if not art:
        return {
            "fresh": False, "score": 0.0, "computed_at": None,
            "data_modified": False, "recommendation": "no_context",
        }

    built_at = art.get("built_at")
    manifest = _loads(art.get("manifest")) or {}
    stats = _loads(art.get("stats_rollup")) or {}
    fact_table = manifest.get("fact_table")
    schema = manifest.get("schema") or "public"

    # 2) time factor — exponential decay from built_at
    from dlm.validity import _parse_dt, _time_factor, BASE_HALF_LIFE_SECONDS
    now = datetime.now(timezone.utc).replace(tzinfo=None)
    refreshed = _parse_dt(built_at) or now
    age_seconds = max(0.0, (now - refreshed).total_seconds())
    t_factor = _time_factor(age_seconds, BASE_HALF_LIFE_SECONDS)

    # 3) change factor — the change signal since the artifact was built. The
    #    per-element rule is the same on both source kinds; the counter differs:
    #    a warehouse table's row modifications from pg_stat_user_tables, an
    #    Engine table's source version from GET /v1/catalog/tables/{id}/version
    #    (a metadata read: the log tail, the snapshot pointer, the listing or
    #    the file identity). A version that moved is a change of at least the
    #    half fraction, as a re-analyzed warehouse table is.
    c_factor = 1.0
    data_modified = False
    versions: Dict[str, Any] = {}
    engine_meta = stats.get("engine") if isinstance(stats.get("engine"), dict) else None
    if engine_meta and engine_meta.get("table_id"):
        from dlm.validity import _change_factor
        recorded = engine_meta.get("source_version") or {}
        current = _engine_version(str(engine_meta["table_id"]))
        versions = {"source_version": recorded or None,
                    "current_source_version": (current or {}).get("source_version"),
                    "observed_at_ms": (current or {}).get("observed_at_ms")}
        if current and recorded:
            data_modified = (current["source_version"].get("identity_sha256")
                             != recorded.get("identity_sha256"))
            if data_modified:
                row_counts = stats.get("row_counts") or {}
                rows_at_build = int(row_counts.get(fact_table) or 0) or 1
                c_factor = _change_factor(rows_at_build, 0, 0, True)
    elif fact_table and _RETIREMENT_SERVING.get() is None:
        ds = datasets_svc.get_dataset_by_id(str(dataset_id))
        database = (ds.get("database_name") or _metadata_database()) if ds else _metadata_database()
        try:
            from dlm.validity import _live_change, _change_factor, CHANGE_HALF_FRACTION
            live = _live_change(database, schema)
            live_stats = live.get(fact_table)
            if live_stats:
                mods_now = int(live_stats.get("mods_since_analyze") or 0)
                # row count at build time from stats_rollup
                row_counts = stats.get("row_counts") or {}
                rows_at_build = int(row_counts.get(fact_table) or 0) or 1
                # treat any non-zero mod count as potential data change
                data_modified = mods_now > 0
                c_factor = _change_factor(rows_at_build, mods_now, 0, False)
        except Exception:
            pass

    # Age lowers confidence in the score; only a measured change in the data
    # can make context stale. A table nobody has written to is answered from
    # context however old the build is — rebuilding it on a timer is a full
    # scan for nothing, and on a small server it is a full scan that never ends.
    score = round(t_factor * c_factor, 4)
    fresh = (not data_modified) or score >= _STALE_THRESHOLD

    if art.get("status") != "ready":
        recommendation = "no_context"
    elif fresh:
        recommendation = "use_context"
    else:
        recommendation = "rebuild"

    return {
        "fresh": fresh,
        "score": score,
        "computed_at": built_at,
        "data_modified": data_modified,
        "recommendation": recommendation,
        **({"signal": "engine_source_version", **versions} if engine_meta
           else {"signal": "postgresql_change_counter"}),
    }


def _trigger_background_rebuild(dataset_id: str, actor: Optional[str] = None) -> bool:
    """Kick off a background thread to rebuild the DLM for a dataset if one isn't
    already in progress (or recently completed). Returns True if a rebuild was
    started, False if skipped (cooldown / already running)."""
    now = _time_mod.time()
    with _REBUILD_LOCK:
        if dataset_id in _REBUILD_ACTIVE:
            return False
        last = _REBUILD_COMPLETED_AT.get(dataset_id)
        if last is not None and (now - last) < _REBUILD_COOLDOWN_SECONDS:
            return False
        _REBUILD_ACTIVE.add(dataset_id)

    def _do_rebuild():
        try:
            logger.info("Auto-rebuild started for dataset %s", dataset_id)
            if actor:
                generate_dlm(dataset_id, force=True, actor=actor, role="Admin")
            else:
                generate_dlm(dataset_id, force=True)
            logger.info("Auto-rebuild completed for dataset %s", dataset_id)
        except Exception:
            logger.exception("Auto-rebuild failed for dataset %s", dataset_id)
        finally:
            with _REBUILD_LOCK:
                _REBUILD_COMPLETED_AT[dataset_id] = _time_mod.time()
                _REBUILD_ACTIVE.discard(dataset_id)

    threading.Thread(target=_do_rebuild, daemon=True, name=f"dlm-rebuild-{dataset_id}").start()
    return True


def maybe_auto_rebuild(dataset_id: str, actor: Optional[str] = None,
                       role: str = "Viewer") -> Optional[bool]:
    """Check freshness and trigger a background rebuild when stale. Called from
    the ask/serve path so context stays current without manual intervention.
    Returns True if rebuild was triggered, False if skipped, None if context is
    fresh (no action needed).

    A PostgreSQL-free read needs an identity, so the caller's is installed here
    when one is not already. Without that this returned False for every call
    the ask path made — freshness detected staleness correctly and nothing ever
    acted on it, leaving context to be refreshed only by hand."""
    if _RETIREMENT_SERVING.get() is None:
        if not actor:
            return False
        return _with_serving_identity(
            actor, role, lambda: maybe_auto_rebuild(dataset_id, actor, role))
    freshness = check_freshness(dataset_id)
    if freshness["fresh"]:
        return None
    if freshness["recommendation"] != "rebuild":
        return None
    # The rebuild runs on its own thread, outside this request's serving state,
    # so it has to carry the identity rather than inherit it. Admin because a
    # seeded dataset is owned by `system` and only an Admin may publish for it.
    return _trigger_background_rebuild(dataset_id, actor)


def freshness_status(actor: Optional[str] = None,
                     role: str = "Viewer") -> Dict[str, Any]:
    """Every compiled context's freshness, changing none of them.

    `freshness_sweep` was the only thing that could see the whole fleet, and it
    rebuilds whatever it finds stale — so there was no way to look at freshness
    without acting on it, and between sweeps nothing to look at. This reads the
    same artifacts and reports.

    `rebuilding` is the field a score cannot supply, and the one that decides
    whether a stale context needs a human: stale with a rebuild in flight is
    the system working, stale with none is the system waiting. Both read as
    `recommendation: rebuild`.

    Worst first — a status list nobody can triage is a status list nobody
    reads.
    """
    if not actor:
        return {"checked": 0, "stale": 0, "rebuilding": 0, "uncompiled": 0,
                "datasets": [],
                "skipped": "a PostgreSQL-free read needs a caller identity"}
    if _RETIREMENT_SERVING.get() is None:
        return _with_serving_identity(actor, role,
                                      lambda: freshness_status(actor, role))
    with _REBUILD_LOCK:
        in_flight = set(_REBUILD_ACTIVE)
    rows: List[Dict[str, Any]] = []
    for artifact in _serving_artifacts():
        dataset_id = str((artifact or {}).get("dataset_id") or "")
        if not dataset_id:
            continue
        freshness = check_freshness(dataset_id)
        manifest = _loads((artifact or {}).get("manifest")) or {}
        rows.append({
            "dataset_id": dataset_id,
            "fact_table": manifest.get("fact_table"),
            "status": (artifact or {}).get("status"),
            "built_at": freshness.get("computed_at"),
            "score": freshness["score"],
            "fresh": freshness["fresh"],
            "recommendation": freshness["recommendation"],
            "data_modified": freshness["data_modified"],
            "signal": freshness.get("signal"),
            "rebuilding": dataset_id in in_flight,
        })
    # A context that cannot answer at all outranks one answering from older
    # data, and within either the lowest score is the most urgent.
    order = {"no_context": 0, "rebuild": 1, "use_context": 2}
    rows.sort(key=lambda row: (order.get(row["recommendation"], 3), row["score"]))
    return {
        "checked": len(rows),
        "stale": sum(1 for row in rows if row["recommendation"] == "rebuild"),
        "rebuilding": sum(1 for row in rows if row["rebuilding"]),
        "uncompiled": sum(1 for row in rows if row["recommendation"] == "no_context"),
        "datasets": rows,
    }


def freshness_sweep(actor: Optional[str] = None, role: str = "Admin") -> Dict[str, Any]:
    """Check all datasets and trigger rebuilds for any that are stale. Returns
    a summary of what was found and triggered — useful for cron/health checks.

    The PostgreSQL sweep enumerated `dlm_artifact`, which no longer exists, so
    the retirement path enumerates the compiled artifacts KaveonDB holds for the
    caller instead. It needs an identity to read them: an unattended sweep has
    none and reports that rather than silently checking nothing, which is what
    the disabled sweep did."""
    if not actor:
        return {"checked": 0, "stale": 0, "triggered": 0, "datasets": [],
                "skipped": "a PostgreSQL-free sweep needs a caller identity"}
    if _RETIREMENT_SERVING.get() is None:
        return _with_serving_identity(actor, role,
                                      lambda: freshness_sweep(actor, role))
    results: Dict[str, Any] = {"checked": 0, "stale": 0, "triggered": 0, "datasets": []}
    for artifact in _serving_artifacts():
        dataset_id = str((artifact or {}).get("dataset_id") or "")
        if not dataset_id:
            continue
        results["checked"] += 1
        freshness = check_freshness(dataset_id)
        if freshness["fresh"] or freshness["recommendation"] != "rebuild":
            continue
        results["stale"] += 1
        triggered = _trigger_background_rebuild(dataset_id, actor)
        if triggered:
            results["triggered"] += 1
        results["datasets"].append({"dataset_id": dataset_id,
                                    "score": freshness["score"],
                                    "triggered": triggered})
    return results


_MONTH_RE = re.compile(r"\b(by month|monthly|per month|month over month)\b", re.I)
_YEAR_GRAIN_RE = re.compile(r"\b(by year|yearly|per year|over the years|year over year)\b", re.I)


_MONTH_NAMES = ["january", "february", "march", "april", "may", "june", "july",
                "august", "september", "october", "november", "december"]
_MONTH_RE_NAMED = re.compile(r"\b(" + "|".join(_MONTH_NAMES) + r"|jan|feb|mar|apr|jun|jul|aug|sep|sept|oct|nov|dec)\b", re.I)


def _extract_month(question: str) -> Optional[int]:
    """1–12 when the question names a month as a time slot: next to the year
    ("July 2026", "2026 July") or after a time preposition ("in July"). A bare
    "may" is an English verb far more often than a month, so it needs the year."""
    for m in _MONTH_RE_NAMED.finditer(question):
        name = m.group(1).lower()
        before = question[:m.start()].rstrip()
        after = question[m.end():].lstrip()
        beside_year = bool(re.match(r"(19|20)\d{2}\b", after)) or bool(re.search(r"(19|20)\d{2}$", before))
        after_preposition = bool(re.search(r"\b(in|for|during|of|since)$", before, re.I))
        if beside_year or (after_preposition and name != "may"):
            prefix = name[:3]
            return next(i + 1 for i, full in enumerate(_MONTH_NAMES) if full.startswith(prefix))
    return None


def _time_window(year: Optional[int], relative_time: Optional[str], month: Optional[int] = None) -> Optional[tuple]:
    """[lo, hi) ISO day bounds for the question's time slot; hi None = open."""
    from datetime import date, timedelta
    if year and month:
        nxt = (int(year) + 1, 1) if month == 12 else (int(year), month + 1)
        return (f"{int(year)}-{month:02d}-01", f"{nxt[0]}-{nxt[1]:02d}-01")
    if year:
        return (f"{int(year)}-01-01", f"{int(year) + 1}-01-01")
    if not relative_time:
        return None
    today = date.today()
    if relative_time == "CURRENT_DATE":
        return (today.isoformat(), (today + timedelta(days=1)).isoformat())
    if relative_time.startswith("CURRENT_DATE - INTERVAL '1 day'"):
        return ((today - timedelta(days=1)).isoformat(), today.isoformat())
    literal = relative_time.strip("'")
    if re.fullmatch(r"\d{4}-\d{2}-\d{2}", literal):
        return (literal, None)
    return None


def _day_key(value: Any) -> Optional[str]:
    """A cell's day as an ISO string; None for anything that is not a date."""
    if value is None:
        return None
    text = str(value)
    return text[:10] if re.match(r"\d{4}-\d{2}-\d{2}", text) else None


def _serve_time_window(dataset_id: str, ds: dict, metric_name: str, group_col: Optional[str],
                       filters: List[Dict[str, Any]], date_column: str, year: Optional[int],
                       relative_time: Optional[str], time_group: Optional[str], question: str,
                       top_n: Optional[int], sort_asc: bool, conf: float,
                       month: Optional[int] = None) -> Optional[Dict[str, Any]]:
    """Answer a year / relative-time window or a trend from the precomputed day
    cells of an additive metric: a window sums the days inside [lo, hi); a trend
    rolls the days up to the asked grain; one equality filter or one breakdown
    uses the date|dimension pair cells the cuboid cover stored. Anything else
    returns None and runs live."""
    window = _time_window(year, relative_time, month)
    if time_group and time_group != date_column:
        return None
    if len(filters) > 1 or (filters and group_col):
        return None
    if not window and not time_group:
        return None
    dataset_name = ds.get("dataset_name") or ds.get("name")
    other = filters[0]["column"] if filters else group_col
    if other:
        pair = sorted([date_column, other])
        ctx = _context_answer(dataset_id, metric_name, f"{pair[0]}|{pair[1]}")
        if ctx is None:
            return None
        di = 0 if pair[0] == date_column else 1
        oi = 1 - di
        cells = [(_day_key(r[di]), r[oi], r[2]) for r in ctx["rows"] if r and len(r) >= 3]
    else:
        ctx = _context_answer(dataset_id, metric_name, date_column)
        if ctx is None:
            return None
        cells = [(_day_key(r[0]), None, r[1]) for r in ctx["rows"] if r and len(r) >= 2]
    cells = [c for c in cells if c[0] is not None]
    if not cells:
        return None
    # What the day cells actually cover, before the question's window narrows
    # them. A window that lands outside it holds no days, and summing no days
    # gave 0 — "energy in the last 7 days" answered "Energy is 0" against a
    # dataset whose last day is years back, with no indication that the window
    # was empty rather than the measure.
    #
    # A named year is caught upstream and shifted into range with a note. A
    # relative window cannot be shifted — "the last 7 days" of when? — so the
    # answer says what the data holds instead.
    covered = (min(c[0] for c in cells), max(c[0] for c in cells))
    outside_the_data = None
    if window:
        lo, hi = window
        inside = [c for c in cells if c[0] >= lo and (hi is None or c[0] < hi)]
        if not inside:
            outside_the_data = (
                f"{date_column} holds data from {covered[0]} to {covered[1]}; "
                f"the window this question asks for contains none of it.")
        cells = inside
    if filters:
        want = _normalize(filters[0].get("value"))
        cells = [c for c in cells if _normalize(c[1]) == want]
    grain = None
    if time_group:
        grain = 7 if _MONTH_RE.search(question) else (4 if _YEAR_GRAIN_RE.search(question) else 10)
    label_bits = [str(filters[0].get("value"))] if filters else []
    if year:
        label_bits.append(f"{_MONTH_NAMES[month - 1].title()} {year}" if month else str(year))
    elif relative_time:
        rt_m = _RELATIVE_TIME_RE.search(question) or _RELATIVE_NAMED_RE.search(question)
        label_bits.append(rt_m.group(0).strip() if rt_m else ("today" if _TODAY_RE.search(question) else "yesterday"))
    subtitle = ", ".join(label_bits) or None

    def _sum(values):
        total = None
        for v in values:
            n = _cell_number(v)
            if n is None:
                continue
            total = n if total is None else total + n
        return total

    if grain:
        buckets: Dict[str, list] = {}
        for day, _o, v in cells:
            buckets.setdefault(day[:grain], []).append(v)
        rows = [[k, _sum(vs)] for k, vs in sorted(buckets.items())]
        response = _ctx_response(dataset_id, dataset_name, metric_name, None,
                                 [date_column, metric_name], rows, conf, subtitle=subtitle)
        response.update({"chartType": "line", "xAxis": date_column,
                         "title": metric_name + " over time" + (f" — {subtitle}" if subtitle else ""),
                         "note": outside_the_data})
        return response
    if group_col:
        buckets = {}
        for _d, g, v in cells:
            buckets.setdefault(g, []).append(v)
        rows = [[g, _sum(vs)] for g, vs in buckets.items()]
        if top_n or sort_asc:
            rows = _rank_cells(rows, top_n=top_n, sort_asc=sort_asc)
        else:
            rows.sort(key=lambda r: (r[1] is None, -(r[1] or 0)))
        response = _ctx_response(dataset_id, dataset_name, metric_name, group_col,
                                 [group_col, metric_name], rows, conf, subtitle=subtitle)
        response["note"] = outside_the_data
        return response
    total = _sum(v for _d, _o, v in cells)
    response = _ctx_response(dataset_id, dataset_name, metric_name, None, [metric_name],
                             [[total if total is not None else 0]], conf, subtitle=subtitle)
    response["note"] = outside_the_data
    return response


def _cell_year_bounds(dataset_id: str, metric_name: str, date_column: Optional[str],
                      filters: List[Dict[str, Any]]) -> tuple:
    """(earliest, latest) year with data for the metric, from the day cells —
    the same answer _metric_year_bounds scans for, without the scan."""
    if not date_column or len(filters) > 1:
        return (None, None)
    if filters:
        pair = sorted([date_column, filters[0]["column"]])
        ctx = _context_answer(dataset_id, metric_name, f"{pair[0]}|{pair[1]}")
        if ctx is None:
            return (None, None)
        di = 0 if pair[0] == date_column else 1
        want = _normalize(filters[0].get("value"))
        days = [_day_key(r[di]) for r in ctx["rows"] if r and len(r) >= 3 and _normalize(r[1 - di]) == want and _cell_number(r[2])]
    else:
        ctx = _context_answer(dataset_id, metric_name, date_column)
        if ctx is None:
            return (None, None)
        days = [_day_key(r[0]) for r in ctx["rows"] if r and len(r) >= 2 and _cell_number(r[1])]
    days = [d for d in days if d]
    if not days:
        return (None, None)
    return (int(min(days)[:4]), int(max(days)[:4]))


def _serve_from_context(dataset_id: str, ds: dict, metric_name: str, group_col: Optional[str],
                        top_n: Optional[int], filters: List[Dict[str, Any]],
                        routed: dict, sort_asc: bool = False) -> Optional[Dict[str, Any]]:
    """Serve totals / single-dim breakdowns / single-dim equality filters straight
    from the precomputed answers — no live query."""
    dataset_name = ds.get("dataset_name") or ds.get("name")
    conf = round(routed.get("score", 0.0), 3)

    if not filters:
        ctx = _context_answer(dataset_id, metric_name, group_col or "")
        if ctx is None:
            return None
        rows = ctx["rows"]
        # The cells are stored in the first metric's order; a ranking over any
        # metric orders by the one asked for before it slices.
        if group_col and (sort_asc or top_n):
            rows = _rank_cells(rows, top_n=top_n, sort_asc=sort_asc)
        return _ctx_response(dataset_id, dataset_name, metric_name, group_col, ctx["columns"], rows, conf)

    # exactly one single-dimension equality filter, no group-by → pick the row
    if len(filters) == 1 and not group_col:
        f = filters[0]
        ctx = _context_answer(dataset_id, metric_name, f["column"])
        if ctx is None:
            return None
        want = _normalize(f.get("value"))
        for r in ctx["rows"]:
            if r and _normalize(r[0]) == want:
                return _ctx_response(dataset_id, dataset_name, metric_name, None,
                                     [metric_name], [[r[1]]], conf, subtitle=str(f.get("value")))

    # one filter WITH group_by → 2-dim combo lookup, filter one dim, return the other
    if len(filters) == 1 and group_col:
        f = filters[0]
        pair = sorted([f["column"], group_col])
        ctx = _context_answer(dataset_id, metric_name, f"{pair[0]}|{pair[1]}")
        if ctx is not None:
            want = _normalize(f.get("value"))
            fi = 0 if _normalize(pair[0]) == _normalize(f["column"]) else 1
            gi = 1 - fi
            matched = [[r[gi], r[2]] for r in ctx["rows"]
                       if r and len(r) >= 3 and _normalize(r[fi]) == want]
            if matched:
                label = str(f.get("value"))
                if top_n or sort_asc:
                    matched = _rank_cells(matched, top_n=top_n, sort_asc=sort_asc)
                return _ctx_response(dataset_id, dataset_name, metric_name, group_col,
                                     [group_col, metric_name], matched, conf, subtitle=label)

    # two single-dimension equality filters, no group-by → pick the cell from the
    # precomputed 2-dim combo (if that pair was precomputed). Exact, no DB trip.
    if len(filters) == 2 and not group_col:
        by_col = {f["column"]: f for f in filters}
        cols = sorted(by_col.keys())               # canonical pair order, matches storage
        if len(cols) == 2:
            ctx = _context_answer(dataset_id, metric_name, f"{cols[0]}|{cols[1]}")
            if ctx is None:
                return None
            w0 = _normalize(by_col[cols[0]].get("value"))
            w1 = _normalize(by_col[cols[1]].get("value"))
            for r in ctx["rows"]:
                if r and len(r) >= 3 and _normalize(r[0]) == w0 and _normalize(r[1]) == w1:
                    label = ", ".join(str(f.get("value")) for f in filters)
                    return _ctx_response(dataset_id, dataset_name, metric_name, None,
                                         [metric_name], [[r[2]]], conf, subtitle=label)

    # ── generalized N-dim handler: N filters ± groupby ────────────────────
    # Covers 2+ filters + groupby, 3+ filters no groupby — any combo that was
    # precomputed by dashboard-level curation.
    filter_cols = sorted(f["column"] for f in filters)
    if group_col:
        all_dims = sorted(set(filter_cols + [group_col]))
        key = "|".join(all_dims)
        ctx = _context_answer(dataset_id, metric_name, key)
        if ctx is not None and ctx.get("columns") and ctx.get("rows"):
            cols_list = ctx["columns"]
            dim_count = len(all_dims)
            by_col = {f["column"]: _normalize(f.get("value")) for f in filters}
            col_idx = {c: i for i, c in enumerate(cols_list) if i < dim_count}
            gb_idx = col_idx.get(group_col)
            if gb_idx is not None:
                matched = []
                for r in ctx["rows"]:
                    if not r or len(r) < dim_count + 1:
                        continue
                    if all(_normalize(r[col_idx[fc]]) == by_col[fc]
                           for fc in by_col if fc in col_idx):
                        matched.append([r[gb_idx], r[dim_count]])
                if matched:
                    label = ", ".join(str(f.get("value")) for f in filters)
                    if top_n or sort_asc:
                        matched = _rank_cells(matched, top_n=top_n, sort_asc=sort_asc)
                    return _ctx_response(dataset_id, dataset_name, metric_name, group_col,
                                         [group_col, metric_name], matched, conf, subtitle=label)
    elif len(filters) >= 3:
        key = "|".join(filter_cols)
        ctx = _context_answer(dataset_id, metric_name, key)
        if ctx is not None and ctx.get("columns") and ctx.get("rows"):
            cols_list = ctx["columns"]
            n = len(filter_cols)
            by_col = {f["column"]: _normalize(f.get("value")) for f in filters}
            col_idx = {c: i for i, c in enumerate(cols_list) if i < n}
            for r in ctx["rows"]:
                if not r or len(r) < n + 1:
                    continue
                if all(_normalize(r[col_idx[fc]]) == by_col[fc]
                       for fc in by_col if fc in col_idx):
                    label = ", ".join(str(f.get("value")) for f in filters)
                    return _ctx_response(dataset_id, dataset_name, metric_name, None,
                                         [metric_name], [[r[n]]], conf, subtitle=label)

    # ── proportional multi-filter fallback ──────────────────────────────
    # When exact N-dim combos aren't precomputed, approximate by scaling
    # single-dim breakdowns with each filter's proportional weight.
    if len(filters) >= 2:
        grand = _context_answer(dataset_id, metric_name, "")
        if grand is not None and grand["rows"]:
            # Every cell below goes into arithmetic, and a cell with no
            # value is None, not zero. Totalling one raised
            # "unsupported operand type(s) for +: 'int' and 'NoneType'" out of
            # a question that should have had an answer -- a breakdown holding
            # one unmeasured group was enough -- so each is coerced once here
            # and a group with no value is left out of the scaled rows.
            grand_total = _cell_number(grand["rows"][0][0]) if grand["rows"][0] else None
            if grand_total is not None:
                _mm = next((m for m in (ds.get("metrics") or [])
                            if (m.get("name") or m.get("metric_name")) == metric_name), None)
                is_intensive = (_mm.get("metric_type") or "") in ("avg", "ratio") if _mm else False
                weights = []
                for f in filters:
                    if f.get("column") == group_col:
                        continue
                    dim_ctx = _context_answer(dataset_id, metric_name, f["column"])
                    if dim_ctx is None:
                        break
                    want = _normalize(f.get("value"))
                    dim_total = sum((_cell_number(r[1]) or 0)
                                    for r in dim_ctx["rows"] if r and len(r) >= 2)
                    for r in dim_ctx["rows"]:
                        if r and _normalize(r[0]) == want and dim_total:
                            weights.append((_cell_number(r[1]) or 0) / dim_total)
                            break
                    else:
                        break
                else:
                    label = ", ".join(str(f.get("value")) for f in filters)
                    if not group_col:
                        scaled = grand_total
                        if not is_intensive:
                            for w in weights:
                                scaled *= w
                        return _ctx_response(dataset_id, dataset_name, metric_name, None,
                                             [metric_name], [[round(scaled, 1)]], conf,
                                             subtitle=label, approx=True)
                    else:
                        gb_ctx = _context_answer(dataset_id, metric_name, group_col)
                        if gb_ctx is not None:
                            scaled_rows = []
                            for r in gb_ctx["rows"]:
                                if r and len(r) >= 2:
                                    val = _cell_number(r[1])
                                    if val is None:
                                        continue
                                    if not is_intensive:
                                        for w in weights:
                                            val *= w
                                    scaled_rows.append([r[0], round(val, 1)])
                            scaled_rows = _rank_cells(scaled_rows, top_n=top_n,
                                                      sort_asc=sort_asc)
                            return _ctx_response(dataset_id, dataset_name, metric_name,
                                                 group_col, [group_col, metric_name],
                                                 scaled_rows, conf, subtitle=label,
                                                 approx=True)

    return None


def _rank_cells(rows: List[list], *, top_n: Optional[int], sort_asc: bool) -> List[list]:
    """Precomputed cells ordered the way the statement for the same question
    orders them.

    The cells come back in the order the build scan produced them — by the
    cuboid's keys, never by the measure. Slicing that to `top_n` without
    ordering it first returned the first N cells of the cube under the title
    "Top N": "top 3 countries by energy consumption in Europe" answered with
    Albania, a country with no energy figures at all, and Austria, in that
    order. `sort_asc` was ignored outright, so "bottom 3" returned the same
    three rows as "top 3".

    Groups with no value are dropped rather than ordered last, which is what
    `engine_dialect.assemble` writes for the live path as
    `HAVING <agg> IS NOT NULL`: a group with no measurement does not belong in
    a ranking of that measure, and one question must not get two different row
    sets depending on whether the cube happened to cover it.
    """
    measured = [r for r in rows if r and _cell_number(r[-1]) is not None]
    measured.sort(key=lambda r: _num(r[-1]), reverse=not sort_asc)
    return measured[:int(top_n)] if top_n else measured


def _ctx_response(dataset_id, dataset_name, metric_name, group_col, columns, rows, conf, subtitle=None, approx=False):
    title = metric_name + (f" by {group_col}" if group_col else "")
    if subtitle:
        title += f" — {subtitle}"
    return {
        "ok": True, "dataset_id": dataset_id, "dataset_name": dataset_name,
        "from_context": True, "route": "context",
        "columns": columns, "rows": rows,
        "chartType": "bar" if group_col else "kpi",
        "xAxis": _group_cols(group_col)[0] if group_col else None, "yAxis": metric_name, "title": title,
        "note": None, "confidence": conf, "approx": approx,
    }


def _serve_sketch(dataset_id: str, ds: dict, metric_name: str, group_col: Optional[str],
                  top_n: Optional[int], filters: List[Dict[str, Any]],
                  routed: dict) -> Optional[Dict[str, Any]]:
    """Answer a non-additive COUNT(DISTINCT) question from the HLL sketch cuboid by
    unioning the matching cells' registers in memory — no live scan. Covers ANY
    filter subset (and single group-by) over the cuboid dims, including the 3+ filter
    combos the exact precomputed answers don't materialize. Returns None (→ live)
    when the metric has no cuboid or a filter/group-by lands off the cuboid dims."""
    sk = _load_sketches(dataset_id).get(metric_name)
    if not sk or not sk.get("cells"):
        return None
    dims = sk.get("dims") or []
    pos = {d: i for i, d in enumerate(dims)}
    if any(f["column"] not in pos for f in filters):
        return None
    if group_col and group_col not in pos:
        return None
    cons = {pos[f["column"]]: _normalize(f.get("value")) for f in filters}
    cells = sk["cells"]

    def _match(key: tuple) -> bool:
        return all(len(key) > p and _normalize(key[p]) == v for p, v in cons.items())

    dataset_name = ds.get("dataset_name") or ds.get("name")
    conf = round(routed.get("score", 0.0), 3)

    if not group_col:
        sel = [reg for key, reg in cells.items() if _match(key)]
        if not sel:
            return None
        est = hll.union_estimate(sel)
        label = ", ".join(str(f.get("value")) for f in filters) or None
        return _sketch_response(dataset_id, dataset_name, metric_name, None,
                                [metric_name], [[est]], conf, subtitle=label)

    gp = pos[group_col]
    groups: Dict[Any, List[str]] = {}
    for key, reg in cells.items():
        if _match(key) and len(key) > gp:
            groups.setdefault(key[gp], []).append(reg)
    if not groups:
        return None
    rows = [[g, hll.union_estimate(regs)] for g, regs in groups.items()]
    rows.sort(key=lambda r: (r[1] is None, -(r[1] or 0)))
    if top_n:
        rows = rows[:int(top_n)]
    return _sketch_response(dataset_id, dataset_name, metric_name, group_col,
                            [group_col, metric_name], rows, conf)


def _sketch_response(dataset_id, dataset_name, metric_name, group_col, columns, rows, conf, subtitle=None):
    title = metric_name + (f" by {group_col}" if group_col else "")
    if subtitle:
        title += f" — {subtitle}"
    return {
        "ok": True, "dataset_id": dataset_id, "dataset_name": dataset_name,
        "from_context": True, "route": "context", "approx": True,
        "columns": columns, "rows": rows,
        "chartType": "bar" if group_col else "kpi",
        "xAxis": _group_cols(group_col)[0] if group_col else None, "yAxis": metric_name, "title": title,
        "note": "≈ estimated from a HyperLogLog sketch (~1-2% error) · no DB scan",
        "confidence": conf,
    }


def _strip_table_prefix(col: str) -> str:
    """'kaveon_usage_daily.queries_run' → 'queries_run'."""
    return col.rsplit(".", 1)[-1] if "." in col else col


def _serve_in_filter(dataset_id: str, ds: dict, metric_name: str, metric_obj: Optional[dict],
                     group_col: Optional[str], filters: List[Dict[str, Any]],
                     routed: dict) -> Optional[Dict[str, Any]]:
    """Handle IN-operator filters by looking up the precomputed 1-dim answer and
    filtering/aggregating across the matching values. For additive metrics (SUM,
    COUNT), sums across IN values. Falls back to None for non-additive."""
    in_filters = [f for f in filters if f.get("_in")]
    eq_filters = [f for f in filters if not f.get("_in")]

    if len(in_filters) != 1:
        return None

    inf = in_filters[0]
    in_col = inf["column"]
    in_vals = set(_normalize(v) for v in inf["value"])
    dataset_name = ds.get("dataset_name") or ds.get("name")
    conf = round(routed.get("score", 0.0), 3)

    if not eq_filters and not group_col:
        ctx = _context_answer(dataset_id, metric_name, in_col)
        if ctx is None:
            return None
        total = 0
        matched = 0
        for r in ctx["rows"]:
            if r and _normalize(r[0]) in in_vals:
                try:
                    total += float(r[1] or 0)
                    matched += 1
                except (ValueError, TypeError):
                    pass
        if matched:
            label = ", ".join(str(v) for v in inf["value"])
            return _ctx_response(dataset_id, dataset_name, metric_name, None,
                                 [metric_name], [[_json_scalar(total)]], conf, subtitle=label)

    if not eq_filters and group_col:
        pair = sorted([in_col, group_col])
        ctx = _context_answer(dataset_id, metric_name, f"{pair[0]}|{pair[1]}")
        if ctx is not None:
            fi = 0 if _normalize(pair[0]) == _normalize(in_col) else 1
            gi = 1 - fi
            grouped: Dict[str, float] = {}
            for r in ctx["rows"]:
                if r and len(r) >= 3 and _normalize(r[fi]) in in_vals:
                    gk = r[gi]
                    try:
                        grouped[gk] = grouped.get(gk, 0) + float(r[2] or 0)
                    except (ValueError, TypeError):
                        pass
            if grouped:
                rows = [[k, _json_scalar(v)] for k, v in sorted(grouped.items(),
                        key=lambda x: -(x[1] or 0))]
                label = ", ".join(str(v) for v in inf["value"])
                return _ctx_response(dataset_id, dataset_name, metric_name, group_col,
                                     [group_col, metric_name], rows, conf, subtitle=label)

    if len(eq_filters) >= 1:
        filter_cols = sorted(f["column"] for f in eq_filters)
        all_dims = sorted(set(filter_cols + [in_col] + ([group_col] if group_col else [])))
        key = "|".join(all_dims)
        ctx = _context_answer(dataset_id, metric_name, key)
        if ctx is not None and ctx.get("columns") and ctx.get("rows"):
            cols_list = ctx["columns"]
            dim_count = len(all_dims)
            col_idx = {c: i for i, c in enumerate(cols_list) if i < dim_count}
            in_idx = col_idx.get(in_col)
            if in_idx is not None:
                eq_match = {f["column"]: _normalize(f.get("value")) for f in eq_filters}
                if group_col and group_col in col_idx:
                    gb_idx = col_idx[group_col]
                    grouped_r: Dict[str, float] = {}
                    for r in ctx["rows"]:
                        if not r or len(r) < dim_count + 1:
                            continue
                        if _normalize(r[in_idx]) not in in_vals:
                            continue
                        if all(_normalize(r[col_idx[fc]]) == eq_match[fc]
                               for fc in eq_match if fc in col_idx):
                            gk = r[gb_idx]
                            try:
                                grouped_r[gk] = grouped_r.get(gk, 0) + float(r[dim_count] or 0)
                            except (ValueError, TypeError):
                                pass
                    if grouped_r:
                        rows = [[k, _json_scalar(v)] for k, v in sorted(grouped_r.items(),
                                key=lambda x: -(x[1] or 0))]
                        label = ", ".join(str(f.get("value")) for f in eq_filters) + ", " + ", ".join(str(v) for v in inf["value"])
                        return _ctx_response(dataset_id, dataset_name, metric_name, group_col,
                                             [group_col, metric_name], rows, conf, subtitle=label)
                else:
                    total = 0
                    matched_count = 0
                    for r in ctx["rows"]:
                        if not r or len(r) < dim_count + 1:
                            continue
                        if _normalize(r[in_idx]) not in in_vals:
                            continue
                        if all(_normalize(r[col_idx[fc]]) == eq_match[fc]
                               for fc in eq_match if fc in col_idx):
                            try:
                                total += float(r[dim_count] or 0)
                                matched_count += 1
                            except (ValueError, TypeError):
                                pass
                    if matched_count:
                        label = ", ".join(str(f.get("value")) for f in eq_filters) + ", " + ", ".join(str(v) for v in inf["value"])
                        return _ctx_response(dataset_id, dataset_name, metric_name, None,
                                             [metric_name], [[_json_scalar(total)]], conf, subtitle=label)
    return None


def serve_chart(dataset_id: str, metric_column: str, aggregation: str,
                group_by: Optional[str] = None,
                filters: Optional[List[Dict[str, Any]]] = None,
                actor: Optional[str] = None, role: str = "Viewer") -> Dict[str, Any]:
    """Serve a dashboard chart query from precomputed context (dlm_answers / HLL
    sketches) without touching the live database.  Returns ``served=True`` with
    columns/rows on a hit, or ``served=False`` when context can't answer."""
    if actor and _RETIREMENT_SERVING.get() is None:
        return _with_serving_identity(actor, role, lambda: serve_chart(
            dataset_id, metric_column, aggregation, group_by, filters,
        ))
    dataset_id = str(dataset_id)
    metric_column = _strip_table_prefix(metric_column)
    if group_by:
        group_by = _strip_table_prefix(group_by)
    ds = _dataset_by_id(dataset_id)
    if not ds:
        return {"served": False, "reason": "dataset_not_found"}

    freshness_fallback = _stale_context_fallback(dataset_id)
    if freshness_fallback is not None:
        return freshness_fallback

    metrics = ds.get("metrics") or []
    filters = filters or []

    # ── map metric_column + aggregation to a metric name ──────────────────
    metric_name, metric_obj = _resolve_metric(metric_column, aggregation, metrics)
    if not metric_name:
        return {"served": False, "reason": "metric_not_found"}

    # ── validate + normalize filters ────────────────────────────────────
    clean_filters: List[Dict[str, Any]] = []
    has_in = False
    for f in filters:
        op = (f.get("operator") or "=").upper()
        col = _strip_table_prefix(f["column"])
        if op == "IN":
            has_in = True
            vals = [v.strip() for v in str(f["value"]).split(",") if v.strip()]
            if len(vals) == 1:
                clean_filters.append({"column": col, "value": vals[0]})
            else:
                clean_filters.append({"column": col, "value": vals, "_in": True})
        elif op == "=":
            clean_filters.append({"column": col, "value": f["value"]})
        else:
            return {"served": False, "reason": "non_equality_filter"}

    # ── validate group_by against known dimensions ────────────────────────
    group_col: Optional[str] = None
    if group_by:
        spec = _effective_spec(dataset_id)
        dim_spec = spec.get("dimensions") or {}
        if group_by in dim_spec:
            group_col = group_by
        else:
            # try case-insensitive match
            gb_norm = _normalize(group_by)
            for dk in dim_spec:
                if _normalize(dk) == gb_norm:
                    group_col = dk
                    break
        if not group_col:
            return {"served": False, "reason": "dimension_not_found"}

    # ── IN-filter expansion: serve per-value and merge ──────────────────
    dummy_routed = {"score": 1.0}
    if has_in:
        served = _serve_in_filter(dataset_id, ds, metric_name, metric_obj,
                                   group_col, clean_filters, dummy_routed)
    else:
        served = _serve_from_context(dataset_id, ds, metric_name, group_col, None,
                                      clean_filters, dummy_routed)
        if served is None and metric_obj:
            expr = (metric_obj.get("expression") or "")
            if _distinct_col(expr):
                served = _serve_sketch(dataset_id, ds, metric_name, group_col, None,
                                        clean_filters, dummy_routed)

    if served is None:
        return {"served": False}
    if served.get("approx"):
        # Dashboard chart results must preserve the exact SQL semantics.  The
        # generalized proportional estimate assumes independent filters and the
        # chart client does not present an approximation warning, so use the
        # live-query fallback instead of silently rendering an estimate.
        return {"served": False, "reason": "approximate_context"}

    # ── freshness score ───────────────────────────────────────────────────
    fresh = check_freshness(dataset_id)

    return {
        "served": True,
        "columns": served.get("columns", []),
        "rows": served.get("rows", []),
        "from_context": True,
        "freshness": {
            "score": fresh.get("score", 0.0),
            "recommendation": fresh.get("recommendation"),
        },
        "chartType": served.get("chartType"),
        "xAxis": served.get("xAxis"),
        "yAxis": served.get("yAxis"),
        "title": served.get("title"),
        "approx": served.get("approx", False),
        "note": served.get("note"),
    }


def _resolve_metric(metric_column: str, aggregation: str,
                    ds_metrics: List[dict]) -> tuple:
    """Map (column, aggregation) to (metric_name, metric_obj) or (None, None)."""
    agg_upper = aggregation.strip().upper()
    if agg_upper == "COUNT_DISTINCT":
        target_expr = _normalize(f"COUNT(DISTINCT {metric_column})")
    else:
        target_expr = _normalize(f"{agg_upper}({metric_column})")
    for m in ds_metrics:
        name = m.get("name") or m.get("metric_name") or ""
        expr = m.get("expression") or ""
        if _normalize(expr) == target_expr:
            return (name, m)
    mc_norm = _normalize(metric_column)
    agg_base = agg_upper.split("_")[0]
    for m in ds_metrics:
        name = m.get("name") or m.get("metric_name") or ""
        expr = m.get("expression") or ""
        for ident in re.findall(r"[A-Za-z_][A-Za-z0-9_]*", expr):
            if _normalize(ident) == mc_norm and agg_base in expr.upper():
                return (name, m)
    return (None, None)


def _stale_context_fallback(dataset_id: str) -> Optional[Dict[str, Any]]:
    """Decline a stale precomputed answer so the caller executes live SQL.

    The rebuild runs in the background and is protected by the existing
    in-flight/cooldown guard.  ``no_context`` is left to the normal lookup path,
    which provides the more useful metric/dimension/no-answer reason.
    """
    freshness = check_freshness(dataset_id)
    if freshness.get("recommendation") != "rebuild":
        return None
    triggered = _trigger_background_rebuild(dataset_id)
    return {
        "served": False,
        "reason": "stale_context",
        "freshness": {
            "score": freshness.get("score", 0.0),
            "recommendation": "rebuild",
        },
        "rebuild_triggered": triggered,
    }


def serve_chart_multi(dataset_id: str,
                      metric_specs: List[Dict[str, str]],
                      group_by: Optional[str] = None,
                      filters: Optional[List[Dict[str, Any]]] = None,
                      actor: Optional[str] = None, role: str = "Viewer") -> Dict[str, Any]:
    """Serve a multi-metric dashboard chart (stacked bar, combo) by merging
    precomputed per-metric answers. Returns served=True only when ALL metrics
    are answered from context."""
    if actor and _RETIREMENT_SERVING.get() is None:
        return _with_serving_identity(actor, role, lambda: serve_chart_multi(
            dataset_id, metric_specs, group_by, filters,
        ))
    dataset_id = str(dataset_id)
    if group_by:
        group_by = _strip_table_prefix(group_by)
    metric_specs = [
        {**s, "column": _strip_table_prefix(s.get("column", ""))}
        for s in metric_specs
    ]
    ds = _dataset_by_id(dataset_id)
    if not ds:
        return {"served": False, "reason": "dataset_not_found"}

    freshness_fallback = _stale_context_fallback(dataset_id)
    if freshness_fallback is not None:
        return freshness_fallback

    ds_metrics = ds.get("metrics") or []
    filters = filters or []

    clean_filters: List[Dict[str, Any]] = []
    for f in filters:
        if f.get("operator", "=") != "=":
            return {"served": False, "reason": "non_equality_filter"}
        clean_filters.append({"column": _strip_table_prefix(f["column"]), "value": f["value"]})

    group_col: Optional[str] = None
    if group_by:
        spec = _effective_spec(dataset_id)
        dim_spec = spec.get("dimensions") or {}
        if group_by in dim_spec:
            group_col = group_by
        else:
            gb_norm = _normalize(group_by)
            for dk in dim_spec:
                if _normalize(dk) == gb_norm:
                    group_col = dk
                    break
        if not group_col:
            return {"served": False, "reason": "dimension_not_found"}

    resolved = []
    for ms in metric_specs:
        mname, mobj = _resolve_metric(ms["column"], ms["aggregation"], ds_metrics)
        if not mname:
            return {"served": False, "reason": "metric_not_found",
                    "detail": f"{ms['aggregation']}({ms['column']})"}
        resolved.append((mname, mobj, ms))

    dummy_routed = {"score": 1.0}
    per_metric = []
    for mname, mobj, ms in resolved:
        served = _serve_from_context(dataset_id, ds, mname, group_col, None,
                                      clean_filters, dummy_routed)
        if served is None and mobj:
            expr = (mobj.get("expression") or "")
            if _distinct_col(expr):
                served = _serve_sketch(dataset_id, ds, mname, group_col, None,
                                        clean_filters, dummy_routed)
        if served is None:
            return {"served": False, "reason": "no_precomputed_answer",
                    "detail": mname}
        if served.get("approx"):
            return {"served": False, "reason": "approximate_context",
                    "detail": mname}
        per_metric.append((mname, served))

    if not group_col:
        columns = [mn for mn, _ in per_metric]
        row = [s["rows"][0][0] if s.get("rows") and s["rows"][0] else None
               for _, s in per_metric]
        rows = [row]
    else:
        metric_names = [mn for mn, _ in per_metric]
        columns = [group_col] + metric_names
        merged: Dict[str, list] = {}
        for idx, (mn, s) in enumerate(per_metric):
            for r in s.get("rows") or []:
                if not r:
                    continue
                key = _normalize(str(r[0]))
                if key not in merged:
                    merged[key] = [r[0]] + [None] * len(metric_names)
                merged[key][idx + 1] = r[1] if len(r) > 1 else None
        rows = list(merged.values())

    fresh = check_freshness(dataset_id)
    return {
        "served": True,
        "columns": columns,
        "rows": rows,
        "from_context": True,
        "freshness": {
            "score": fresh.get("score", 0.0),
            "recommendation": fresh.get("recommendation"),
        },
        "chartType": per_metric[0][1].get("chartType") if per_metric else None,
        "xAxis": group_col,
        "yAxis": [mn for mn, _ in per_metric],
        "title": None,
        "approx": any(s.get("approx") for _, s in per_metric),
        "note": None,
    }


def filter_values(dataset_id: str, column: str, limit: int = 200,
                  actor: Optional[str] = None, role: str = "Viewer") -> Dict[str, Any]:
    """Return distinct values for a dimension column from precomputed DLM answers.
    No live SQL — instant on any hardware."""
    if actor and _RETIREMENT_SERVING.get() is None:
        return _with_serving_identity(actor, role, lambda: filter_values(dataset_id, column, limit))
    dataset_id = str(dataset_id)
    column = _strip_table_prefix(column)
    ds = _dataset_by_id(dataset_id)
    if not ds:
        return {"ok": False, "reason": "dataset_not_found", "values": []}

    spec = _effective_spec(dataset_id)
    dim_spec = spec.get("dimensions") or {}
    col_norm = _normalize(column)
    matched_col = None
    for dk in dim_spec:
        if _normalize(dk) == col_norm:
            matched_col = dk
            break
    if not matched_col:
        return {"ok": False, "reason": "dimension_not_found", "values": []}

    for metric_name, group_col in _answer_keys(dataset_id):
        if _normalize(group_col) != col_norm:
            continue
        entry = _context_answer(dataset_id, metric_name, group_col)
        if entry and entry.get("rows"):
            vals = sorted(set(
                str(r[0]) for r in entry["rows"] if r and r[0] is not None
            ))[:limit]
            return {
                "ok": True,
                "column": matched_col,
                "values": [{"key": v, "value": v} for v in vals],
                "from_context": True,
            }

    return {"ok": False, "reason": "no_precomputed_values", "values": []}


# --------------------------------------------------------------------------- #
# dashboard-level curation — N-dim combos from filters × chart groupbys        #
# --------------------------------------------------------------------------- #

MAX_CURATION_DIM = 4
CURATION_CELL_CAP = 5000


def _precompute_n_dim(dataset_id: str, database: str, schema: str, fact: str,
                      combo: tuple, mdefs: list, now: str) -> int:
    """Precompute a single N-dim GROUP BY combo for all metrics. Returns stored count."""
    n = len(combo)
    key = "|".join(combo)
    dim_sel = ", ".join(f"{_qid(d)} AS g{j}" for j, d in enumerate(combo))
    met_sel = ", ".join(f"{expr} AS {alias}" for alias, _, expr in mdefs)
    where = " AND ".join(f"{_qid(d)} IS NOT NULL" for d in combo)
    tbl = f"{_qid(schema)}.{_qid(fact)}" if schema else _qid(fact)
    order = mdefs[0][0]
    try:
        res = _execute_dataset_query(
            f"SELECT {dim_sel}, {met_sel} FROM {tbl} "
            f"WHERE {where} GROUP BY {', '.join(_qid(d) for d in combo)} "
            f"ORDER BY {order} DESC LIMIT {CURATION_CELL_CAP}", database)
        rows = res.get("rows") or res.get("rows_objects") or []
        if not rows:
            return 0
        norm = [_row_vals(r) for r in rows]
        stored = 0
        for j, (_, name, _) in enumerate(mdefs):
            out = []
            for rv in norm:
                row = [_json_scalar(rv[k]) for k in range(n)]
                row.append(_json_scalar(rv[n + j] if n + j < len(rv) else None))
                out.append(row)
            _store_answer(dataset_id, name, key, list(combo) + [name], out, now)
            stored += 1
        return stored
    except Exception:
        if _RETIREMENT_BUILD.get() is not None:
            raise
        return 0


def _dashboard_combos(dashboard_id: str, actor: Optional[str] = None) -> Dict[str, set]:
    """Derive per-dataset N-dim combos from a dashboard's filters × chart groupbys.
    Returns {dataset_id: set of dim tuples (sorted, 3+ dims)}."""
    from itertools import combinations as _combs
    import services.charts as chart_svc
    import services.dashboards as dash_svc

    dash = dash_svc.get_dashboard_by_id(dashboard_id, actor, "Admin")
    if not dash:
        return {}

    filters_raw = _loads(dash.get("filters")) or []
    chart_ids = _loads(dash.get("charts")) or []

    ds_filters: Dict[str, set] = {}
    for f in filters_raw:
        col = _strip_table_prefix(f.get("column") or "")
        ds_id = str(f.get("datasetId") or "")
        if col and ds_id:
            ds_filters.setdefault(ds_id, set()).add(col)

    ds_groupbys: Dict[str, set] = {}
    for cid in chart_ids:
        chart = chart_svc.get_chart_by_id(str(cid), actor, "Admin")
        if not chart:
            continue
        qc = _loads(chart.get("query_config")) or {}
        ds_id = str(qc.get("dataset_id") or "")
        if not ds_id:
            continue
        for gb in qc.get("groupby") or []:
            ds_groupbys.setdefault(ds_id, set()).add(_strip_table_prefix(gb))

    result: Dict[str, set] = {}
    for ds_id in set(ds_filters) | set(ds_groupbys):
        f_dims = sorted(ds_filters.get(ds_id, set()))
        g_dims = sorted(ds_groupbys.get(ds_id, set()))
        combos: set = set()

        for nf in range(1, min(len(f_dims) + 1, MAX_CURATION_DIM + 1)):
            for f_sub in _combs(f_dims, nf):
                if len(f_sub) >= 3:
                    combos.add(tuple(sorted(f_sub)))
                for gb in g_dims:
                    if gb not in f_sub:
                        c = tuple(sorted(list(f_sub) + [gb]))
                        if len(c) <= MAX_CURATION_DIM:
                            combos.add(c)

        if combos:
            result[ds_id] = combos
    return result


def curate_dashboard(dashboard_id: str, actor: Optional[str] = None) -> Dict[str, Any]:
    """Curate through an isolated compiled-context transaction after retirement."""
    if _RETIREMENT_BUILD.get() is not None:
        return _curate_dashboard_impl(dashboard_id, actor)
    if not actor:
        raise RuntimeError("PostgreSQL-free dashboard curation requires actor identity")
    state = _RetirementBuildState()
    token = _RETIREMENT_BUILD.set(state)
    try:
        result = _curate_dashboard_impl(dashboard_id, actor)
        if not result.get("ok"):
            return result
        dataset_ids = sorted(_dashboard_combos(dashboard_id, actor))
        for dataset_id in dataset_ids:
            artifact = get_dlm(dataset_id, actor, "Admin")
            if not artifact:
                raise RuntimeError(f"Compiled DLM artifact is missing for dataset {dataset_id}")
            context = artifact.get("compiled_context")
            if not isinstance(context, dict):
                raise RuntimeError(f"Compiled DLM context is missing for dataset {dataset_id}")
            replacements = state.answer_sets.get(str(dataset_id), [])
            replace_keys = {(item.get("metric_name"), item.get("group_col")) for item in replacements}
            existing_answers = [item for item in (context.get("answers") or [])
                                if (item.get("metric_name"), item.get("group_col")) not in replace_keys]
            payload = {key: value for key, value in artifact.items() if key != "version"}
            payload["built_at"] = _now_iso()
            payload["compiled_context"] = {
                "values": context.get("values") or [],
                "answers": existing_answers + replacements,
                "sketches": context.get("sketches") or [],
                "router": context.get("router") or {},
                "curation": context.get("curation") or {},
            }
            from services import dlm_generation_cutover
            dlm_generation_cutover.publish(payload, actor)
        return result
    finally:
        _RETIREMENT_BUILD.reset(token)


def _curate_dashboard_impl(dashboard_id: str, actor: Optional[str] = None) -> Dict[str, Any]:
    """Precompute N-dim answer combos driven by a dashboard's filter×chart definitions.
    Stores in the same dlm_answers table — serve_chart picks them up transparently."""
    ensure_tables()
    combo_map = _dashboard_combos(dashboard_id, actor)
    if not combo_map:
        return {"ok": False, "reason": "no_combos_needed"}

    total_stored = 0
    total_combos = 0
    now = _now_iso()

    for ds_id, combos in combo_map.items():
        ds = datasets_svc.get_dataset_by_id(ds_id, actor, "Admin")
        if not ds:
            continue
        database = ds.get("database_name") or ds.get("database")
        schema_name = ds.get("schema_name") or ds.get("schema")
        fact = ds.get("table_name") or ds.get("fact_table")
        metrics = ds.get("metrics") or []
        if not fact or not metrics:
            continue

        mdefs = []
        for i, m in enumerate(metrics):
            name = m.get("name") or m.get("metric_name")
            expr = m.get("expression")
            if name and expr:
                mdefs.append((f"m{i}", name, expr))
        if not mdefs:
            continue

        for combo in sorted(combos):
            n = _precompute_n_dim(ds_id, database, schema_name, fact,
                                  combo, mdefs, now)
            total_stored += n
            if n:
                total_combos += 1

        _evict_answers(ds_id)

    return {
        "ok": True,
        "dashboard_id": dashboard_id,
        "combos_computed": total_combos,
        "answers_stored": total_stored,
    }


def _curate_linked_dashboards(dataset_id: str, actor: Optional[str] = None) -> int:
    """Find dashboards that reference this dataset and curate their N-dim combos.
    Called at the end of generate_dlm to keep dashboard curation in sync."""
    try:
        if _RETIREMENT_BUILD.get() is not None:
            if not actor:
                raise RuntimeError("Retirement dashboard curation requires actor identity")
            from services import product_store
            all_dashes = []
            for record in product_store.list_records("dashboard", actor, "Admin", max_records=1000):
                document = record.get("document")
                if isinstance(document, dict):
                    all_dashes.append({"id": record.get("id"), **document})
        else:
            rows = meta.query("SELECT id, charts, filters FROM dashboards", [])
            all_dashes = rows.get("rows_objects", rows.get("rows", []))
    except Exception:
        if _RETIREMENT_BUILD.get() is not None:
            raise
        return 0

    curated = 0
    for dash in all_dashes:
        if not isinstance(dash, dict):
            continue
        dash_id = dash.get("id")
        filters_raw = _loads(dash.get("filters")) or []
        charts_raw = _loads(dash.get("charts")) or []

        ds_ids = set()
        for f in filters_raw:
            ds_id = str(f.get("datasetId") or "")
            if ds_id:
                ds_ids.add(ds_id)

        if str(dataset_id) not in ds_ids:
            for cid in charts_raw:
                try:
                    import services.charts as chart_svc
                    chart = chart_svc.get_chart_by_id(str(cid), actor, "Admin")
                    if chart:
                        qc = _loads(chart.get("query_config")) or {}
                        cds = str(qc.get("dataset_id") or "")
                        if cds == str(dataset_id):
                            ds_ids.add(cds)
                            break
                except Exception:
                    continue

        if str(dataset_id) in ds_ids and dash_id:
            result = curate_dashboard(str(dash_id), actor)
            if result.get("ok"):
                curated += result.get("answers_stored", 0)
    return curated


# --------------------------------------------------------------------------- #
# incremental refresh — delta processing for new data                          #
# --------------------------------------------------------------------------- #

def _metric_agg_type(expr: str) -> str:
    """Classify metric additivity from its expression."""
    e = (expr or "").strip().upper()
    if e.startswith("SUM("):
        return "additive"
    if e.startswith("COUNT(") and "DISTINCT" not in e:
        return "additive"
    if e.startswith("MIN(") or e.startswith("MAX("):
        return "semi_additive"
    return "non_additive"


def incremental_refresh(dataset_id: str) -> Dict[str, Any]:
    """Refresh DLM answers using delta processing when possible.
    Additive metrics (SUM, COUNT) merge deltas from new rows.
    Non-additive metrics trigger a full recompute of that answer."""
    dataset_id = str(dataset_id)
    ensure_tables()

    ds = datasets_svc.get_dataset_by_id(dataset_id)
    if not ds:
        return {"ok": False, "reason": "dataset_not_found"}

    art = get_dlm(dataset_id)
    if not art:
        return generate_dlm(dataset_id)

    stats = _loads(art.get("stats_rollup")) or {}
    watermark = stats.get("watermark") or {}
    prev_count = watermark.get("row_count", 0)

    database = ds.get("database_name") or ds.get("database")
    schema_name = ds.get("schema_name") or ds.get("schema")
    fact = ds.get("table_name") or ds.get("fact_table")
    date_col = ds.get("date_column")
    if not fact:
        return {"ok": False, "reason": "no_fact_table"}

    tbl = f"{_qid(schema_name)}.{_qid(fact)}" if schema_name else _qid(fact)
    try:
        cr = _execute_dataset_query(f"SELECT COUNT(*) AS cnt FROM {tbl}", database)
        row = (cr.get("rows") or cr.get("rows_objects") or [{}])[0]
        cur_count = int(row.get("cnt") if isinstance(row, dict) else row[0])
    except Exception:
        cur_count = 0

    if cur_count <= prev_count and prev_count > 0:
        return {"ok": True, "no_new_data": True, "row_count": cur_count}

    new_rows = cur_count - prev_count
    prev_date = watermark.get("max_date")

    metrics = ds.get("metrics") or []
    additive_metrics = [m for m in metrics
                        if _metric_agg_type(m.get("expression", "")) == "additive"]

    if date_col and prev_date and additive_metrics and new_rows < cur_count * 0.5:
        merged = _delta_merge(dataset_id, database, schema_name, fact, tbl,
                              date_col, prev_date, metrics)
    else:
        result = generate_dlm(dataset_id, force=True)
        merged = result.get("answers_precomputed", 0)

    max_date = None
    if date_col:
        try:
            dr = _execute_dataset_query(
                f"SELECT MAX({_qid(date_col)}) AS mx FROM {tbl}", database)
            drow = (dr.get("rows") or dr.get("rows_objects") or [{}])[0]
            max_date = str(drow.get("mx") if isinstance(drow, dict) else drow[0])
        except Exception:
            pass

    stats["watermark"] = {
        "row_count": cur_count,
        "max_date": max_date,
        "built_at": _now_iso(),
        "method": "incremental" if new_rows < cur_count * 0.5 else "full_rebuild",
        "delta_rows": new_rows,
    }
    try:
        meta.execute("UPDATE dlm_artifact SET stats_rollup = @param0 WHERE dataset_id = @param1",
                     [json.dumps(stats, default=str), str(dataset_id)])
    except Exception:
        pass

    _evict_answers(dataset_id)
    _SKETCH_CACHE.pop(dataset_id, None)
    _RANGE_CACHE.pop(dataset_id, None)

    return {"ok": True, "method": stats["watermark"]["method"],
            "delta_rows": new_rows, "answers_refreshed": merged}


def _delta_merge(dataset_id: str, database: str, schema: str, fact: str,
                 tbl: str, date_col: str, prev_date: str,
                 metrics: List[dict]) -> int:
    """Compute deltas for rows added since prev_date and merge into existing answers.
    Returns count of answers updated."""
    keys = _answer_keys(dataset_id)
    if not keys:
        return 0

    where_new = f"{_qid(date_col)} > '{str(prev_date).replace(chr(39), chr(39)*2)}'"
    now = _now_iso()
    updated = 0

    for metric_name, group_col in keys:
        entry = _context_answer(dataset_id, metric_name, group_col)
        if not entry:
            continue
        m = next((m for m in metrics
                  if (m.get("name") or m.get("metric_name")) == metric_name), None)
        if not m:
            continue
        expr = m.get("expression", "")
        agg = _metric_agg_type(expr)

        if not group_col:
            if agg != "additive":
                continue
            try:
                dr = _execute_dataset_query(
                    f"SELECT {expr} AS v FROM {tbl} WHERE {where_new}", database)
                drow = (dr.get("rows") or dr.get("rows_objects") or [{}])[0]
                delta = float(drow.get("v") if isinstance(drow, dict) else drow[0] or 0)
            except Exception:
                continue
            old_val = float(entry["rows"][0][0]) if entry["rows"] and entry["rows"][0] else 0
            _store_answer(dataset_id, metric_name, "", [metric_name],
                          [[_json_scalar(old_val + delta)]], now)
            updated += 1
            continue

        dims = group_col.split("|")
        if agg != "additive":
            continue

        dim_sel = ", ".join(_qid(d) for d in dims)
        try:
            dr = _execute_dataset_query(
                f"SELECT {dim_sel}, {expr} AS v FROM {tbl} "
                f"WHERE {where_new} AND {' AND '.join(_qid(d) + ' IS NOT NULL' for d in dims)} "
                f"GROUP BY {dim_sel}", database)
            delta_rows = dr.get("rows") or dr.get("rows_objects") or []
        except Exception:
            continue
        if not delta_rows:
            continue

        existing = {tuple(_normalize(r[k]) for k in range(len(dims))): r
                    for r in entry["rows"] if r and len(r) > len(dims)}
        for drow in delta_rows:
            rv = _row_vals(drow)
            dim_key = tuple(_normalize(rv[k]) for k in range(len(dims)))
            delta_val = float(rv[len(dims)] or 0)
            if dim_key in existing:
                old = existing[dim_key]
                old[len(dims)] = _json_scalar(float(old[len(dims)] or 0) + delta_val)
            else:
                new_row = [_json_scalar(rv[k]) for k in range(len(dims))]
                new_row.append(_json_scalar(delta_val))
                entry["rows"].append(new_row)
                existing[dim_key] = new_row

        _store_answer(dataset_id, metric_name, group_col,
                      entry["columns"], entry["rows"], now)
        updated += 1

    return updated


def _metric_year_bounds(database: str, schema: str, table: str, date_column: Optional[str],
                        metric: dict, columns: List[dict], filters: List[Dict[str, Any]]) -> tuple:
    """(earliest, latest) year for which *metric* actually has data under the
    given entity filters — e.g. India's Total Energy spans 2020..2024 even though
    the table's 'year' column reaches 2025. Returns (None, None) when it can't be
    determined (COUNT(*), no date column, query error)."""
    if not date_column:
        return (None, None)
    mcols = _metric_columns([metric], columns, date_column)
    if not mcols:
        return (None, None)
    conds = [f"{_qid(c)} IS NOT NULL" for c in mcols]
    for f in filters:
        conds.append(f"{_qid(f['column'])} = '{str(f['value']).replace(chr(39), chr(39) * 2)}'")
    import database.pool as pool
    tbl = f"{_qid(schema)}.{_qid(table)}" if schema else _qid(table)
    dc = _qid(date_column)
    try:
        res = _execute_dataset_query(
            f"SELECT MIN({dc}) AS mn, MAX({dc}) AS mx FROM {tbl} WHERE {' AND '.join(conds)}", database)
    except Exception:
        return (None, None)
    rows = res.get("rows") or res.get("rows_objects") or []
    if not rows:
        return (None, None)
    row = rows[0]
    mn = row.get("mn") if isinstance(row, dict) else row[0]
    mx = row.get("mx") if isinstance(row, dict) else row[1]

    def _yr(v):
        if v is None:
            return None
        try:
            return int(v) if isinstance(v, int) else int(str(v)[:4])
        except Exception:
            return None
    return (_yr(mn), _yr(mx))


def _hit_column(hit: Dict[str, Any]) -> Optional[str]:
    """The dimension column a value-index hit belongs to."""
    col = hit.get("key_column") or hit.get("column")
    if col:
        return col
    ek = str(hit.get("element_key") or "")
    return ek.rsplit(".", 1)[-1] if ek else None


def _resolve_entity_filters(dataset_id: str, question: str, choices: Optional[Dict[str, str]] = None,
                            ambiguous: Optional[List[Dict[str, Any]]] = None,
                            matched: Optional[set] = None,
                            unapplied: Optional[List[Dict[str, Any]]] = None) -> List[Dict[str, Any]]:
    """Resolve value phrases in the question to (column, value) filters via the
    value index. Longest n-grams first so "United States" wins over "United".
    One filter per column. A value indexed under several columns ("Enterprise"
    as a license, a segment and a team size) is appended to `ambiguous` and
    left unfiltered unless `choices` pins the column for it; a further value of
    a column already filtered ("Germany and France") goes to `unapplied`. Every
    phrase the index recognised is added lower-cased to `matched`, so the
    caller can tell which words of the question the answer accounts for."""
    words = re.findall(r"[A-Za-z0-9][A-Za-z0-9&.\-]*", question)
    out: List[Dict[str, Any]] = []
    used_cols: set = set()
    used_spans: set = set()
    va = _effective_spec(dataset_id).get("value_aliases") or {}   # curated e.g. "smb" -> "Team"
    choices = choices or {}
    n = len(words)
    for size in (3, 2, 1):
        for i in range(0, n - size + 1):
            if any((i + k) in used_spans for k in range(size)):
                continue
            phrase = " ".join(words[i:i + size])
            if phrase.isdigit():          # years/counts are not dimension values
                continue
            # single stop/short words never denote a value ("in" != India)
            if size == 1 and (phrase.lower() in _STOPWORDS or len(phrase) < 3):
                continue
            hits = resolve_value(dataset_id, va.get(phrase.lower(), phrase), limit=8, exact_only=True)
            if not hits:
                continue
            if matched is not None:
                matched.add(phrase.lower())
            columns: List[str] = []
            for hit in hits:
                c = _hit_column(hit)
                if c and c not in columns and c not in used_cols:
                    columns.append(c)
            if not columns:
                # a second value of a column already filtered ("Germany and
                # France"): recognised, not applied — the caller says so
                if unapplied is not None:
                    unapplied.append({"value": phrase, "columns": sorted({_hit_column(h) for h in hits if _hit_column(h)})})
                for k in range(size):
                    used_spans.add(i + k)
                continue
            if len(columns) > 1:
                pinned = choices.get("value") if choices.get("value_phrase") == phrase.lower() else None
                pinned = str(pinned).split("=", 1)[0] if pinned else None
                if pinned in columns:
                    columns = [pinned]
                else:
                    if ambiguous is not None:
                        ambiguous.append({"value": phrase, "columns": columns})
                    for k in range(size):
                        used_spans.add(i + k)
                    continue
            col = columns[0]
            h = next(hit for hit in hits if _hit_column(hit) == col)
            if not col or col in used_cols:
                continue
            used_cols.add(col)
            for k in range(size):
                used_spans.add(i + k)
            out.append({"column": col, "value": h.get("key_value") or h.get("value"),
                        "element_key": h.get("element_key")})
    return out


_FILTER_PREPOSITION_RE = re.compile(
    r"\b(?:in|for|from|within|at|with)\s+(?:(?:the|a|an)\s+)?([A-Za-z][A-Za-z&.\-]*(?:\s+[A-Za-z][A-Za-z&.\-]*){0,2})",
    re.I)
_RANKING_WORDS = frozenset({
    "top", "bottom", "highest", "lowest", "most", "least", "fewest", "largest", "smallest",
    "biggest", "greatest", "best", "worst", "first", "last", "which", "there", "many", "much",
    "please", "only", "just", "also", "about", "compared", "compare", "breakdown", "split",
})


def _unresolved_terms(question: str, consumed: set, vocabulary: set,
                      metric_tokens: set, grammar: Optional[set] = None) -> List[str]:
    """The words of a question that look like a filter but resolved to nothing:
    the object of a filter preposition ("desktop users *in finance*") and a
    qualifier right before the measure's name ("*finance* users"). A phrase is
    trimmed at the first word the dataset already accounts for — a value the
    index matched, a metric, dimension or column name, a stopword — so "in the
    finance sector" yields "finance" and "users by platform in Europe" nothing."""
    known = (set(consumed) | vocabulary | _STOPWORDS | _GENERIC_METRIC_TOKENS | _RANKING_WORDS
             | set(grammar or ()))
    known_stems = {_stem(t) for t in known}
    # Prefix matching ("seconds" against a metric's "sec") is the dataset's own
    # vocabulary only: a grammar word is a whole word, never a prefix.
    heads = [t for t in vocabulary if len(t) >= 3]

    def accounted(word: str) -> bool:
        w = _normalize(word)
        return (not w or w.isdigit() or len(w) < 3 or w in known or _stem(w) in known_stems
                or any(w in c.split() for c in consumed)
                or any(w.startswith(h) for h in heads))   # "seconds" against a metric's "sec"

    found: List[str] = []

    def add(words: List[str]) -> None:
        phrase = " ".join(words)
        if phrase and phrase.lower() not in consumed and phrase.lower() not in {f.lower() for f in found}:
            found.append(phrase)

    for m in _FILTER_PREPOSITION_RE.finditer(question):
        kept: List[str] = []
        for w in m.group(1).split():
            if accounted(w):
                break
            kept.append(w)
        if kept:
            add(kept)
    words = re.findall(r"[A-Za-z][A-Za-z&.\-]*", question)
    for i in range(1, len(words)):
        w = _normalize(words[i])
        if (w in metric_tokens or _stem(w) in metric_tokens) and not accounted(words[i - 1]) \
                and len(words[i - 1]) >= 4 and words[i - 1].isalpha():
            add([words[i - 1]])
    return found


def _unplaced_content_words(question: str, vocabulary: set, consumed: set,
                            grammar: Optional[set] = None) -> List[str]:
    """Words the dataset cannot account for at all, in question order.

    `_unresolved_terms` looks at the two shapes a stray filter takes — the
    object of a preposition, and a qualifier in front of a measure's name. A
    word at the head of the sentence is neither, so "churn by region" over a
    dataset of revenue and orders passed through unexamined and the default
    measure answered it.

    This is only consulted where the question named no measure at all, so its
    job is narrow: name the word that made the question unanswerable instead
    of letting the default answer a different one. The accounting is the same
    as `_unresolved_terms` uses — a value the index matched, a metric,
    dimension or column name, a stem or prefix of one, a stopword, a
    quantifier, a ranking word, grammar — and a seed synonym of a measure
    counts too, so "sales" over a dataset of `revenue` is a question this
    dataset can answer rather than a word it cannot place.

    That allowance runs one way only: the dataset's words are expanded and the
    question's word must land in the result. Expanding both sides and
    intersecting is what let `churn` reach `revenue` through the shared synonym
    `turnover` in the first place, and it would have let it straight back in
    here.
    """
    known = (set(consumed) | vocabulary | _STOPWORDS | _GENERIC_METRIC_TOKENS
             | _RANKING_WORDS | set(grammar or ()))
    known |= {t for word in vocabulary for t in _expand_tokens({word})}
    known_stems = {_stem(t) for t in known}
    heads = [t for t in vocabulary if len(t) >= 3]
    out: List[str] = []
    for word in re.findall(r"[A-Za-z][A-Za-z&.\-]*", question):
        w = _normalize(word)
        if (not w or len(w) < 4 or w in known or _stem(w) in known_stems
                or any(w in c.split() for c in consumed)
                or any(w.startswith(h) for h in heads)):
            continue
        if w not in out:
            out.append(w)
    return out


def _distinctive(tokens: set) -> set:
    """Tokens that can tell one metric from another: aggregate words are
    dropped before synonym expansion as well as after, so "total" in a
    question never reaches "Total actions" through its own synonyms."""
    return _expand_tokens(set(tokens) - _GENERIC_METRIC_TOKENS) - _GENERIC_METRIC_TOKENS


_TIME_PHRASE_RES = None


def _strip_time_phrases(question: str) -> str:
    """The question without its time expressions, so "last 7 days" cannot
    pull a duration metric and "in 2026" cannot pull a year-named column."""
    global _TIME_PHRASE_RES
    if _TIME_PHRASE_RES is None:
        _TIME_PHRASE_RES = (_RELATIVE_TIME_RE, _RELATIVE_NAMED_RE, _TODAY_RE, _YESTERDAY_RE,
                            re.compile(r"\b(?:in|for|during|of)?\s*(?:19|20)\d{2}\b", re.I))
    out = question
    for rx in _TIME_PHRASE_RES:
        out = rx.sub(" ", out)
    return out


# How a reader asks for a rendering rather than for a measure: "as a bar
# chart", "show me a chart of", "can i get a world map". These say how to draw
# the answer, never what to count, so they are taken out of the question before
# anything matches against it — the same reason time expressions are.
#
# The bare words are not enough on their own: a dataset can legitimately
# measure "Charts Created", and "how many charts were created" must still
# reach it. So only these phrasings count, each one a request to draw.
_PRESENTATION_RE = re.compile(
    r"""
      \b(?:as|in|into|using)\s+(?:a|an|the)?\s*
        (?:world\s+)?(?:bar|line|pie|area|donut|scatter|column|map|world\smap|table)?\s*
        (?:chart|graph|plot|map|table|visuali[sz]ation|diagram)\b
    | \b(?:show|give|get|draw|plot|chart|graph|map|render|display|visuali[sz]e)\s+
        (?:me\s+)?(?:a|an|the)?\s*
        (?:world\s+)?(?:bar|line|pie|area|donut|scatter|column|map)?\s*
        (?:chart|graph|plot|map|visuali[sz]ation|diagram)?\s*
        (?:of|for)?\b
    | \b(?:can|could|would)\s+(?:i|you|we)\s+(?:get|have|see|make)\b
    | \b(?:world\s+map|bar\schart|line\schart|pie\schart|map\schart)\b
    # A bare rendering noun behind an article — what is left of "can i get a
    # world map chart" once the phrases above have gone. The article is what
    # keeps this off a measure: "how many charts were created" has none.
    | \b(?:a|an|the)\s+(?:chart|graph|plot|map|table|visuali[sz]ation|diagram)\b
    """,
    re.I | re.X,
)


def _strip_presentation_phrases(question: str) -> str:
    """The question without its rendering request.

    "chart" overlaps the metric "Charts Created", so "Show me a chart of that"
    and "can i get a world map chart" both answered "Charts Created" — the
    reader asked how to draw something and was told how many charts exist.
    A rendering request names no measure, so it is removed before the question
    is matched, exactly as a time expression is.

    Only the phrasings that are requests to draw are removed. "how many charts
    were created" names a measure and keeps its words.

    Applied until it settles, because one pass is not enough: removing "world
    map" from "can i get a world map chart" leaves "a ... chart", a phrase the
    scanner has already passed. Bounded, so a pattern that somehow kept
    matching could not spin.
    """
    out = question
    for _ in range(3):
        stripped = _PRESENTATION_RE.sub(" ", out)
        if stripped == out:
            break
        out = stripped
    return out


def _match_metric(qset: set, metrics: List[dict], extra: Optional[Dict[str, List[str]]] = None,
                  default_metric: Optional[str] = None) -> Optional[dict]:
    """Pick the metric whose name/expression/alias tokens best overlap the question,
    ignoring generic quantifier words so a distinctive term like "users" wins over a
    generic one like "total". Uses stem expansion so "selling" matches "sales",
    "exported" matches "exports", etc. Falls back to the curated default metric,
    else the simplest additive metric (COUNT(*)), else the first."""
    if not metrics:
        return None
    q = _distinctive(qset)
    best, best_score = None, 0
    for m in metrics:
        name = m.get("name") or m.get("metric_name") or ""
        expr = m.get("expression") or ""
        toks = _distinctive(set(_tokenize(name)) | set(_tokenize(expr)) | set(_syn(name, extra)))
        score = len(q & toks)
        if score > best_score:
            best, best_score = m, score
    if best:
        return best
    if default_metric:
        for m in metrics:
            if (m.get("name") or m.get("metric_name")) == default_metric:
                return m
    # Prefer the simplest additive metric (COUNT(*) / SUM) over non-additive ones
    # (COUNT(DISTINCT ...)) when the question didn't name a specific metric — a
    # generic "how many" / "total number" question wants the row count, not an
    # arbitrary first metric like "Countries Tracked".
    for m in metrics:
        expr = (m.get("expression") or "").upper().strip()
        if expr in ("COUNT(*)", "COUNT(1)") or (expr.startswith("SUM(") and "DISTINCT" not in expr):
            return m
    # Among remaining, prefer additive (no DISTINCT / AVG) over non-additive
    for m in metrics:
        expr = (m.get("expression") or "").upper()
        if "DISTINCT" not in expr and "AVG" not in expr:
            return m
    return metrics[0]


def _match_group_by(question: str, dims: List[dict],
                    extra: Optional[Dict[str, List[str]]] = None) -> Optional[str]:
    """Detect a 'by <dimension>' / 'per <dimension>' grouping and map it to a
    dimension column, using per-dataset curated aliases."""
    m = re.search(r"\b(?:by|per|across|for each)\s+([A-Za-z][A-Za-z ]*)", question, re.I)
    if not m:
        return None
    target = _expand_tokens(set(_tokenize(m.group(1))))
    if not target:
        return None
    for d in dims:
        col = d.get("column_name") or d.get("name") or ""
        ctoks = _expand_tokens(set(_tokenize(col)) | set(_syn(col, extra)))
        if target & ctoks:
            return col
    return None


def _match_any_dim(question: str, dims: List[dict],
                   extra: Optional[Dict[str, List[str]]] = None,
                   exclude: Optional[set] = None) -> Optional[str]:
    """Find a dimension named anywhere in the question. Handles plurals ('orgs'
    -> org, 'countries' -> country) and typos via singular-strip + 4-char prefix.

    A dimension named outright (its own words or a curated alias) wins over one
    only a lexicon synonym reaches, which wins over a prefix guess — so "top 5
    countries by users" is country, never a dimension whose synonyms happen to
    contain "user". `exclude` drops the tokens that already named the measure.

    The quantifier words go too, and the prefix tier is why. "total" is a seed
    synonym of "count", "count" shares its first four letters with "country",
    and so "total deaths by" was answered as a breakdown by country — a
    dimension the question never mentions, reached from the word "total"
    through two hops. Those words are discounted at every other stage
    (`_distinctive`, `_names_metric`, `_ROUTE_NOISE`); a dimension named
    outright in a "by <x>" phrase is resolved by `_group_by_candidates`
    without coming through here, so an explicit "by total" still works.
    """
    words = ({_normalize(t) for t in _tokenize(question)}
             - set(exclude or ()) - _GENERIC_METRIC_TOKENS)
    named = words | {_stem(t) for t in words}
    qt = _expand_tokens(words)
    cols = [c for c in ((d.get("column_name") or d.get("name") or "").strip() for d in dims)
            if _normalize(c)]
    for col in cols:
        if named & _name_tokens(col, extra):
            return col
    for col in cols:
        if qt & _expand_tokens({_normalize(col)} | set(_syn(col, extra))):
            return col
    for col in cols:
        cn = _normalize(col)
        if len(cn) >= 4 and any(len(tn) >= 4 and tn[:4] == cn[:4] for tn in qt):
            return col
    return None


def _extract_year(question: str) -> Optional[int]:
    m = re.search(r"\b(19|20)\d{2}\b", question)
    return int(m.group(0)) if m else None


_RELATIVE_TIME_RE = re.compile(
    r"\b(?:(?:in|from|over)\s+)?(?:the\s+)?last\s+(\d+)\s+(day|week|month|year)s?\b", re.I)
_RELATIVE_NAMED_RE = re.compile(
    r"\b(?:(?:in|from|over)\s+)?(?:the\s+)?(this|last|past)\s+(week|month|quarter|year)\b", re.I)
_TODAY_RE = re.compile(r"\btoday\b", re.I)
_YESTERDAY_RE = re.compile(r"\byesterday\b", re.I)


def _extract_relative_time(question: str) -> Optional[str]:
    """Parse relative time expressions into a SQL-embeddable interval clause.
    Returns an expression like ``CURRENT_DATE - INTERVAL '7 days'`` or None."""
    from datetime import date, timedelta
    today = date.today()
    m = _RELATIVE_TIME_RE.search(question)
    if m:
        n, unit = int(m.group(1)), m.group(2).lower()
        days = {"day": 1, "week": 7, "month": 30, "year": 365}[unit] * n
        return f"'{(today - timedelta(days=days)).isoformat()}'"
    m = _RELATIVE_NAMED_RE.search(question)
    if m:
        _qual, unit = m.group(1).lower(), m.group(2).lower()
        days = {"week": 7, "month": 30, "quarter": 91, "year": 365}[unit]
        return f"'{(today - timedelta(days=days)).isoformat()}'"
    if _TODAY_RE.search(question):
        return "CURRENT_DATE"
    if _YESTERDAY_RE.search(question):
        return "CURRENT_DATE - INTERVAL '1 day'"
    return None


def _bulk_value_index(dataset_ids: List[str], *, serving: bool,
                      per_col: int = 6) -> tuple[Dict[str, Dict[str, List[str]]], Dict[str, int]]:
    """Sample values and indexed-value counts for many artifacts in one read.

    Returns ``({dataset_id: {column: [value, ...]}}, {dataset_id: count})``.
    Per artifact this is what ``_sample_values`` and ``_value_count`` answer;
    gathered here so a banner covering every compiled dataset costs one read
    rather than two per dataset. On the serving path the artifacts are already
    in memory, so each is read from there.
    """
    unique = [did for did in dict.fromkeys(dataset_ids) if did]
    samples: Dict[str, Dict[str, List[str]]] = {}
    counts: Dict[str, int] = {}
    if not unique:
        return samples, counts

    if serving:
        for did in unique:
            samples[did] = _sample_values(did, per_col)
            counts[did] = _value_count(did)
        return samples, counts

    placeholders = ", ".join(f"@param{index}" for index in range(len(unique)))
    try:
        res = meta.query(
            "SELECT dataset_id, element_key, value_text, freq FROM dlm_value_index "
            f"WHERE dataset_id IN ({placeholders}) ORDER BY dataset_id, freq DESC",
            list(unique),
        )
    except Exception:
        logger.exception("Bulk value-index read failed for the context banner")
        return samples, counts

    for row in res.get("rows_objects", res.get("rows", [])):
        if not isinstance(row, dict):
            continue
        did = str(row.get("dataset_id"))
        counts[did] = counts.get(did, 0) + 1
        column = (row.get("element_key") or "").split(".")[-1]
        value = row.get("value_text")
        if not column or value is None:
            continue
        bucket = samples.setdefault(did, {}).setdefault(column, [])
        if len(bucket) < per_col and value not in bucket:
            bucket.append(value)
    return samples, counts


# The banner's last answer, served to a reader from memory while a recheck
# runs behind the response.
#
# A cache that checked before answering could not make this instant. Its key
# has to be a digest of the dataset, definition and run records — the catalog's
# own snapshot identity is unusable, because it advances on every product write
# and the platform records its query history in that same catalog, so running
# one query would invalidate a banner that could not have changed. But taking
# that digest means three catalog listings, and the Engine answers any product
# listing in about half a second regardless of how few records it returns
# (defect D-3, Engine-side). So a *hit* still paid ~1.4s and saved only the
# nine artifact reads: measured in the cluster, 2.82s cold against 1.45s warm.
#
# Answering from memory first and rechecking behind the response is what makes
# a repeat load cost nothing. The two windows, and why they are these:
#
#   COVERAGE_FRESH_FOR — inside this an answer is served and no recheck is
#   started at all. One page load reads this banner from two components, and a
#   reader who reloads straight away is the case the whole thing exists for;
#   collapsing those asks the Engine for nothing.
#
#   COVERAGE_MAX_SERVED_AGE — past this an answer is not served from memory and
#   the caller waits for the recheck. This is the explicit bound on how stale
#   the banner can be, and what it bounds is a write by *another* process: a
#   second API replica, or the hourly freshness CronJob landing on one. A
#   generation this process performs invalidates immediately, so context a
#   reader just generated is on their next load rather than five minutes later.
#   Waiting is also never worse than the behaviour this replaces — an unchanged
#   digest returns the stored answer without re-fetching a single artifact,
#   which is exactly what the old warm path did for 1.45s.
COVERAGE_FRESH_FOR = 10.0
COVERAGE_MAX_SERVED_AGE = 300.0

_COVERAGE_CACHE = revalidating_cache.RevalidatingCache(
    "dlm-coverage",
    fresh_for=COVERAGE_FRESH_FOR,
    max_served_age=COVERAGE_MAX_SERVED_AGE,
    # One entry per reader and role that has loaded the page recently.
    max_entries=64,
)


def _revalidated_coverage(actor: str, role: str,
                          previous: Optional[tuple]) -> tuple:
    """Recheck what the catalog says about compiled content; rebuild if it moved.

    This runs behind the response, on a thread that inherits none of the
    request's context, so it installs its own serving state rather than
    touching the request's.
    """
    token = _RETIREMENT_SERVING.set(_RetirementServingState(actor, role))
    try:
        identity = _loaded_identity()
        if not identity:
            # The listing failed. The reader still gets a banner, built the
            # slow always-correct way, and nothing is remembered: an answer we
            # cannot place in the catalog's history must not be served later as
            # though we could.
            return _coverage_rows(), None
        if previous is not None and previous[1] == identity:
            # Nothing compiled has moved, so the answer already held still
            # describes it and its artifacts need not be fetched to say so.
            return previous
        return _coverage_rows(), identity
    finally:
        _RETIREMENT_SERVING.reset(token)




def warm_coverage(actor: str, role: str = "Viewer") -> str:
    """Fill the banner's cache for one principal before that principal asks.

    Same validation the reader's recheck runs, and the same key — ``(actor,
    role)`` — so what is filled here can only ever be served back to the
    principal it was computed for. Returns what the cache did (see
    ``RevalidatingCache.warm``)
    whose banner comes from the legacy metadata DB, where the read is two
    local queries and there is nothing to warm. Raises what the Engine raised,
    so the warmer can report the read it could not make.
    """
    if not actor:
        raise ValueError("warming the context banner requires a principal")
    return _COVERAGE_CACHE.warm(
        (actor, role),
        lambda previous: _revalidated_coverage(actor, role, previous),
    )


def coverage(actor: Optional[str] = None, role: str = "Viewer") -> List[Dict[str, Any]]:
    """What context is available to test against — one row per compiled DLM, with
    the date range, row count, and value coverage. Drives the homepage banner.

    Served from memory with no Engine round trip while the last recheck is
    inside its staleness bound; the recheck runs behind the response. The page
    was paying six seconds on every visit, and still 1.45s once cached, to
    redraw a strip that only changes when a context does.
    """
    if actor and _RETIREMENT_SERVING.get() is None:
        return _with_serving_identity(actor, role, lambda: coverage())
    state = _RETIREMENT_SERVING.get()
    if state is None:
        # The legacy metadata-DB path is two local reads and needs no cache.
        return _coverage_rows()
    # This is the home page's first read, so it is also where the warmer
    # learns who is reading: the principal is noted so the entry below is kept
    # inside its freshness bound for as long as they are around, instead of
    # ageing out between visits and being paid for again.
    from services import warm_reads
    warm_reads.note_principal(state.actor, state.role)
    # Keyed by caller and role: the payload is visibility filtered, so one
    # person's banner is never served to another.
    return _COVERAGE_CACHE.serve(
        (state.actor, state.role),
        lambda previous: _revalidated_coverage(state.actor, state.role, previous),
    )


def _coverage_rows() -> List[Dict[str, Any]]:
    """Build the banner from whatever the current serving state can read."""
    ensure_tables()
    if _RETIREMENT_SERVING.get() is not None:
        res = {"rows_objects": _serving_artifacts()}
    else:
        res = meta.query(
            "SELECT dataset_id, manifest, stats_rollup, status, built_at FROM dlm_artifact "
            "ORDER BY built_at DESC", []
        )
    rows = list(res.get("rows_objects", res.get("rows", [])))
    # The value index for every artifact on the banner, in one read. Asked for
    # one artifact at a time this was a sample read plus a count read per
    # artifact, and the banner is the one caller — so the page paid two round
    # trips per dataset to decorate a strip above the composer.
    serving = _RETIREMENT_SERVING.get() is not None
    bulk_samples, bulk_counts = _bulk_value_index(
        [str(r.get("dataset_id")) for r in rows], serving=serving,
    )
    out: List[Dict[str, Any]] = []
    for r in rows:
        did = str(r.get("dataset_id"))
        manifest = _loads(r.get("manifest")) or {}
        stats = _loads(r.get("stats_rollup")) or {}
        row_counts = stats.get("row_counts") or {}
        # An exact row count is reported when the artifact recorded one, and
        # reported as absent when it did not. It is deliberately not computed
        # here: measuring it means a dataset document read and a COUNT(*) per
        # table through the Engine, and when a source cannot answer — an
        # external database has no native catalog — nothing is written back, so
        # the attempt repeated on every load of the page this banner sits on.
        # Exact counts are established when the DLM is built or analysed.
        max_rows = max(row_counts.values()) if row_counts else None
        if max_rows is None:
            wm = stats.get("watermark") or {}
            max_rows = wm.get("row_count") or None
        cols = manifest.get("columns") or []
        samples = bulk_samples.get(did, {})
        out.append({
            "dataset_id": did,
            "name": manifest.get("name"),
            "date_column": manifest.get("date_column"),
            "date_range": stats.get("date_range"),
            "row_count": max_rows,
            "row_count_source": stats.get("row_count_source"),
            "values_indexed": bulk_counts.get(did, 0),
            "columns_count": len(cols),
            "dimensions": [
                {"column": c.get("name"), "values": samples.get(c.get("name"), [])}
                for c in cols if c.get("is_dimension")
            ],
            "metrics": [m.get("name") for m in (manifest.get("metrics") or []) if m.get("name")],
            "status": r.get("status"),
            "built_at": r.get("built_at"),
        })
    return out


def _native_row_counts(database: str, schema: str, tables: List[str]) -> Dict[str, int]:
    """Return exact row counts through Kaveon Engine for native catalog tables.

    External databases deliberately return no values here: this migration path
    must not introduce PostgreSQL data scans merely to decorate a dataset card.
    """
    if not database or not tables:
        return {}
    source = _native_catalog(database)
    if not source:
        return {}
    counts: Dict[str, int] = {}
    for table in sorted(set(t for t in tables if t)):
        relation = f"{_qid(schema)}.{_qid(table)}" if schema else _qid(table)
        try:
            result = _execute_dataset_query(
                f"SELECT COUNT(*) AS row_count FROM {relation}", database)
            rows = result.get("rows_objects") or result.get("rows") or []
            if not rows:
                continue
            row = rows[0]
            value = row.get("row_count") if isinstance(row, dict) else row[0]
            if value is not None and int(value) >= 0:
                counts[table] = int(value)
        except (IndexError, KeyError, TypeError, ValueError):
            logger.warning("Engine row count was invalid for %s.%s", schema, table)
        except Exception:
            logger.exception("Engine row count failed for %s.%s", schema, table)
    return counts


def _native_catalog(database: str) -> Optional[Dict[str, Any]]:
    """Whether *database* is an active, native-adapter Engine catalog.

    This asked the `catalog_sources` table, and the retirement branch replaced
    it with an unconditional yes on the reasoning that the Engine's own failure
    would be the authority. That holds only where an Engine catalog is the one
    kind of database there is. A registered Fabric, Azure SQL, PostgreSQL,
    MySQL or StarRocks source is not an Engine catalog, and answering yes for
    one sends its queries down the Engine path instead of the connection pool.

    So the question is asked again, of the store that holds the answer now.
    `kaveon-system` is the identity the catalog-source reads already use
    (`routers/lab.py`), since a catalog's existence is not a per-user fact.
    """
    if _RETIREMENT_BUILD.get() is not None:
        return {"engine_catalog": database}
    bound = _BOUND_ENGINE_CATALOG.get()
    if bound and bound == database:
        return {"engine_catalog": database}
    try:
        from services import product_read_authority
        if not product_read_authority.enabled("sources"):
            return None
        for document in product_read_authority.list_documents("sources", "kaveon-system", "Admin"):
            if (document.get("source_kind") == "catalog"
                    and document.get("lifecycle") == "active"
                    and document.get("adapter_type") == "native"
                    and document.get("catalog_identity") == database):
                return {"engine_catalog": database}
    except Exception:
        # A store that cannot answer is not a licence to assume yes: claiming a
        # catalog that is not there would route an external source's queries
        # into the Engine.
        return None
    return None


# ── Engine-backed datasets ─────────────────────────────────────────────────
# A dataset bound to an Engine table by id (`source: {kind: engine, table_id}`)
# is answered on the Engine: its statements run through the bridge, its
# answer-from-context is the Engine's cube, and its freshness signal is the
# table's source version. A dataset over a native catalog that predates the
# binding (bound by `database_name` alone) is Engine-backed too; its table id
# is resolved once through the catalog API and remembered for the process.

_SERVICE_ACTOR = "kaveon-system"
# The catalog of the dataset being compiled, so build-time statements route
# to the Engine whether or not the platform registry lists the catalog.
_BOUND_ENGINE_CATALOG: ContextVar[Optional[str]] = ContextVar("dlm_bound_engine_catalog", default=None)
_TABLE_ID_CACHE: Dict[str, Dict[str, Any]] = {}


def _engine_binding(ds: dict, native: Optional[bool] = None) -> Optional[Dict[str, Any]]:
    """`{table_id, catalog, schema, table}` for an Engine-backed dataset, else
    None. `native` is whether the dataset's catalog is a registered native
    catalog, when the caller already looked."""
    catalog = ds.get("database_name") or ""
    schema = ds.get("schema_name") or ""
    table = ds.get("table_name") or ds.get("fact_table") or ""
    source = datasets_svc.source_binding(ds.get("source"))
    if source:
        return {"table_id": source["table_id"], "catalog": catalog, "schema": schema, "table": table}
    if native is None:
        native = bool(_native_catalog(catalog)) if catalog else False
    if not (catalog and schema and table) or not native:
        return None
    key = str(ds.get("id") or "")
    cached = _TABLE_ID_CACHE.get(key)
    if cached and cached.get("table") == (catalog, schema, table):
        return dict(cached["binding"])
    from services import engine_bridge
    try:
        definition = engine_bridge.table_definition(catalog, schema, table, _SERVICE_ACTOR, "Admin")
    except Exception:
        logger.warning("Engine table id could not be resolved for %s.%s.%s", catalog, schema, table)
        return None
    binding = {"table_id": str(definition.get("id") or ""), "catalog": catalog, "schema": schema, "table": table,
               "shape": definition.get("shape") if isinstance(definition.get("shape"), dict) else None}
    if not binding["table_id"]:
        return None
    if key:
        _TABLE_ID_CACHE[key] = {"table": (catalog, schema, table), "binding": binding}
    return binding


def _with_engine_column_types(ds: dict, columns: list) -> list:
    """The dataset's columns, retyped from the Engine where it knows better.

    A dataset's record of a column's type drifts from the table it reads. 144
    was modelled when `event_date` was a warehouse DATE and still said so after
    the same column landed in the lake as text, so the assembled predicate
    compared a DATE literal to a Utf8 column and the Engine refused the
    statement outright. What the statement runs against is the Engine's
    definition, so that is what decides the type. A column the Engine does not
    report keeps the dataset's type, which leaves a federated or
    partly-modelled dataset untouched.
    """
    if not columns:
        return columns
    binding = _engine_binding(ds)
    if not binding:
        return columns
    try:
        from services import engine_datasets
        table = engine_datasets.resolve_table(binding["table_id"], _SERVICE_ACTOR, "Admin")
    except Exception:
        logger.warning("Engine column types unavailable for dataset %s", ds.get("id"))
        return columns
    engine_types = {str(column.get("name") or ""): column.get("data_type")
                    for column in (table.get("columns") or [])
                    if isinstance(column, dict) and column.get("data_type")}
    if not engine_types:
        return columns
    return [
        {**column, "data_type": engine_types.get(
            str(column.get("column_name") or column.get("name") or ""), column.get("data_type"))}
        for column in columns
    ]


def _engine_version(table_id: str) -> Optional[Dict[str, Any]]:
    """The table's current source version from `GET /v1/catalog/tables/{id}/version`
    — a metadata read, no data page — or None when the Engine cannot say."""
    from services import engine_bridge
    try:
        version = engine_bridge.table_version(table_id, _SERVICE_ACTOR, "Admin")
    except Exception:
        logger.warning("Engine source version unavailable for table %s", table_id)
        return None
    if not isinstance(version, dict) or not isinstance(version.get("source_version"), dict):
        return None
    return version


def _engine_facts(binding: Optional[dict], columns: List[dict],
                  shape: Optional[dict]) -> Optional["auto_curation.TableFacts"]:
    """What the Engine knows about the bound table, for auto-curation: its
    statistics record and, when every column it would name already carries its
    sketch, one `APPROX_*` statement answered from those statistics. Both are
    metadata reads — a table that was never analyzed simply yields facts the
    derivation degrades against, and a probe that the Engine would have had to
    scan for is discarded rather than run."""
    if not binding:
        return None
    from services import engine_bridge
    try:
        statistics = engine_bridge.table_statistics(binding["table_id"], _SERVICE_ACTOR, "Admin")
    except Exception as error:
        logger.info("Engine statistics unavailable for %s: %s", binding["table_id"], type(error).__name__)
        return None
    if not isinstance(statistics, dict):
        return None
    arrow_types = {str(c.get("column_name") or c.get("name") or ""): c.get("data_type")
                   for c in columns or []}
    qualified = f"{binding['catalog']}.{binding['schema']}.{binding['table']}"

    def run_probe(sql: str):
        result = engine_bridge.execute(sql, binding["catalog"], _SERVICE_ACTOR, "Analyst",
                                       binding["schema"] or None, timeout=60,
                                       settings={"use_statistics": True, "result_cache": False})
        rows = result.get("data") or result.get("rows") or []
        record = result.get("query_details") if isinstance(result.get("query_details"), dict) else {}
        row = rows[0] if rows else None
        if isinstance(row, dict):
            row = list(row.values())
        return row, (record or {}).get("execution")

    return auto_curation.facts_from_engine(statistics, shape, arrow_types,
                                           run_probe=run_probe, table=qualified)


def _change_counter(database: str, schema: str, table: Optional[str]) -> Dict[str, Any]:
    """The warehouse's change counter for the fact table as read now — the
    version a warehouse answer reflects. PostgreSQL's `pg_stat_user_tables`
    counters; `unavailable` on a source without them."""
    if not (database and table):
        return {"kind": "unavailable"}
    from dlm.validity import _live_change
    live = _live_change(database, schema).get(table)
    if not live:
        return {"kind": "unavailable", "table": table}
    return {"kind": "postgresql_change_counter", "table": table,
            "row_count": live.get("row_count"), "mods_since_analyze": live.get("mods_since_analyze"),
            "last_analyze": live.get("last_analyze"), "observed_at": _now_iso()}


_STATS_CACHE: Dict[str, dict] = {}


def _artifact_stats(dataset_id: str) -> Dict[str, Any]:
    """The artifact's stats rollup (row counts, watermark, the Engine binding
    or the change-counter snapshot), cached per dataset until a regeneration."""
    if _RETIREMENT_SERVING.get() is not None:
        artifact = _serving_artifact(dataset_id) or {}
        return _loads(artifact.get("stats_rollup")) or {}
    if dataset_id in _STATS_CACHE:
        return _STATS_CACHE[dataset_id]
    ensure_tables()
    row = meta.query_one("SELECT stats_rollup FROM dlm_artifact WHERE dataset_id = @param0", [dataset_id]) or {}
    stats = _loads(row.get("stats_rollup")) or {}
    _STATS_CACHE[dataset_id] = stats
    return stats


def _backfill_native_row_counts(dataset_id: str, stats: Dict[str, Any]) -> Dict[str, int]:
    """Backfill old ready artifacts once, preserving the existing DLM payload."""
    ds = datasets_svc.get_dataset_by_id(str(dataset_id))
    if not ds:
        return {}
    database = ds.get("database_name") or _metadata_database()
    schema = ds.get("schema_name") or "public"
    counts = _native_row_counts(
        database,
        schema,
        _dataset_tables(ds.get("columns") or [], ds.get("dimensions") or [],
                        ds.get("table_name") or ds.get("fact_table")),
    )
    if counts:
        stats["row_counts"] = counts
        stats["row_count_source"] = "kaveon_engine_exact"
        watermark = stats.setdefault("watermark", {})
        watermark["row_count"] = max(counts.values())
        meta.execute(
            "UPDATE dlm_artifact SET stats_rollup = @param0 WHERE dataset_id = @param1",
            [json.dumps(stats, default=str), str(dataset_id)],
        )
    return counts


def _sample_values(dataset_id: str, per_col: int = 6) -> Dict[str, List[str]]:
    """A few example indexed values per dimension column — for the banner hover."""
    if _RETIREMENT_SERVING.get() is not None:
        artifact = _serving_artifact(dataset_id) or {}
        rows = sorted(((artifact.get("compiled_context") or {}).get("values") or []),
                      key=lambda row: row.get("freq", 0), reverse=True)
        res = {"rows_objects": rows}
    else:
        res = meta.query(
            "SELECT element_key, value_text, freq FROM dlm_value_index "
            "WHERE dataset_id = @param0 ORDER BY freq DESC", [dataset_id])
    out: Dict[str, List[str]] = {}
    for r in res.get("rows_objects", res.get("rows", [])):
        if not isinstance(r, dict):
            continue
        col = (r.get("element_key") or "").split(".")[-1]
        v = r.get("value_text")
        if not col or v is None:
            continue
        lst = out.setdefault(col, [])
        if len(lst) < per_col and v not in lst:
            lst.append(v)
    return out


def _usage_rollup(schema: str, columns: List[dict], dimensions: List[dict],
                  snapshots: Dict[str, dict]) -> Dict[str, Any]:
    per_table: Dict[str, int] = {}
    tables = {(c.get("table_name") or "").strip() for c in columns if c.get("table_name")}
    for tbl in tables:
        snap = snapshots.get(profiler.table_key(schema, tbl))
        if snap and snap.get("usage_count") is not None:
            per_table[tbl] = int(snap.get("usage_count") or 0)
    return {"per_table": per_table}


# --------------------------------------------------------------------------- #
# persistence                                                                  #
# --------------------------------------------------------------------------- #


def _persist_value_index(dataset_id: str, rows: List[Dict[str, Any]]) -> None:
    state = _RETIREMENT_BUILD.get()
    if state is not None:
        if len(rows) > _MAX_COMPILED_INDEX_ROWS:
            raise RuntimeError("Compiled DLM value index exceeds its row bound")
        state.values = [dict(row) for row in rows]
        return
    meta.execute("DELETE FROM dlm_value_index WHERE dataset_id = @param0", [dataset_id])
    for r in rows:
        try:
            meta.execute(
                "INSERT INTO dlm_value_index (id, dataset_id, element_key, value_text, "
                "value_norm, key_column, key_value, freq, source) VALUES "
                "(@param0,@param1,@param2,@param3,@param4,@param5,@param6,@param7,@param8)",
                [r["id"], r["dataset_id"], r["element_key"], r["value_text"],
                 r["value_norm"], r.get("key_column"), r.get("key_value"),
                 r.get("freq", 0.0), r.get("source")],
            )
        except Exception:
            # duplicate normalized value within a column, etc. — skip, don't fail the build
            continue


def _upsert_artifact(dataset_id: str, manifest: dict, stats_rollup: dict,
                     usage_rollup: dict, source_hash: str, status: str) -> None:
    state = _RETIREMENT_BUILD.get()
    if state is not None:
        state.manifest = dict(manifest)
        return
    now = _now_iso()
    existing = meta.query_one(
        "SELECT version FROM dlm_artifact WHERE dataset_id = @param0", [dataset_id]
    )
    m, s, u = json.dumps(manifest, default=str), json.dumps(stats_rollup, default=str), json.dumps(usage_rollup, default=str)
    if existing:
        meta.execute(
            "UPDATE dlm_artifact SET version = version + 1, manifest = @param0, "
            "stats_rollup = @param1, usage_rollup = @param2, source_hash = @param3, "
            "built_at = @param4, status = @param5 WHERE dataset_id = @param6",
            [m, s, u, source_hash, now, status, dataset_id],
        )
    else:
        meta.execute(
            "INSERT INTO dlm_artifact (dataset_id, version, manifest, stats_rollup, "
            "usage_rollup, source_hash, built_at, status) VALUES "
            "(@param0,1,@param1,@param2,@param3,@param4,@param5,@param6)",
            [dataset_id, m, s, u, source_hash, now, status],
        )


def _upsert_router(dataset_id: str, ds: dict, columns: List[dict],
                   metrics: List[dict], value_rows: List[Dict[str, Any]]) -> None:
    name = ds.get("dataset_name") or ds.get("name") or ""
    desc = ds.get("description") or ""
    col_names = [c.get("column_name") or c.get("name") or "" for c in columns]
    met_names = [m.get("name") or m.get("metric_name") or "" for m in metrics]
    top_values = [r["value_text"] for r in sorted(value_rows, key=lambda x: x.get("freq", 0), reverse=True)[:40]]
    summary = f"{name}. {desc}".strip()
    terms = sorted({
        t for src in [name, desc, *col_names, *met_names, *top_values]
        for t in _tokenize(src)
    })
    state = _RETIREMENT_BUILD.get()
    if state is not None:
        state.router = {"summary": summary, "terms": terms, "updated_at": _now_iso()}
        return
    now = _now_iso()
    existing = meta.query_one("SELECT dataset_id FROM dlm_router WHERE dataset_id = @param0", [dataset_id])
    terms_json = json.dumps(terms)
    if existing:
        meta.execute(
            "UPDATE dlm_router SET summary = @param0, terms = @param1, updated_at = @param2 "
            "WHERE dataset_id = @param3",
            [summary, terms_json, now, dataset_id],
        )
    else:
        meta.execute(
            "INSERT INTO dlm_router (dataset_id, summary, terms, updated_at) VALUES "
            "(@param0,@param1,@param2,@param3)",
            [dataset_id, summary, terms_json, now],
        )


# --------------------------------------------------------------------------- #
# small helpers                                                                #
# --------------------------------------------------------------------------- #


def _metadata_database() -> str:
    try:
        from config import settings
        return getattr(settings, "METADATA_DATABASE", "") or ""
    except Exception:
        import os
        return os.environ.get("METADATA_DATABASE", "")


def reproduce(dataset_id: str, sql: str, actor: str, role: str) -> Dict[str, Any]:
    """Run an answer's `reproduce` block: the same statement as a live read.
    On the Engine the statement runs with `use_statistics = false` and
    `result_cache = false`, so neither the cube, the statistics nor a cached
    result may answer it; on the warehouse it runs through the dataset's
    query plane. The result carries the rows and the evidence of this run, so
    a client can set the two headline numbers side by side."""
    from fastapi import HTTPException
    ds = datasets_svc.get_dataset_by_id(str(dataset_id), actor, role)
    if not ds:
        return {"ok": False, "reason": "dataset_not_found"}
    database = ds.get("database_name") or _metadata_database()
    schema = ds.get("schema_name") or "public"
    fact = ds.get("table_name") or ds.get("fact_table") or ""
    dataset_id = str(dataset_id)
    if datasets_svc.source_binding(ds.get("source")):
        binding = _engine_binding(ds)
    else:
        binding = _engine_binding(ds, native=bool(_native_catalog(database)))
    t0 = _time_mod.monotonic()
    if binding:
        from services.engine_bridge import execute
        settings = dict(REPRODUCE_SETTINGS)
        run_as, run_role = _engine_principal(actor, role)
        try:
            result = execute(sql, binding["catalog"], run_as, run_role, binding["schema"] or None,
                             timeout=_ASK_TIMEOUT_SECONDS, settings=settings)
        except HTTPException as error:
            detail = error.detail if isinstance(error.detail, dict) else {"message": str(error.detail)}
            return {"ok": False, "reason": "query_failed",
                    "message": str(detail.get("message") or "Engine query failed")}
        record = result.get("query_details") if isinstance(result.get("query_details"), dict) else None
        columns, rows = _engine_rows(result)
        evidence = _engine_evidence(dataset_id, ds, binding, sql, settings, _engine_lane(record),
                                    record, result, len(rows), run_as)
    else:
        try:
            result = pool.execute_query(sql, database, timeout_seconds=_ASK_TIMEOUT_SECONDS,
                                        max_rows=_REPRODUCE_MAX_ROWS)
        except HTTPException:
            raise
        except Exception as error:
            return {"ok": False, "reason": "query_failed", "message": _failure_reason(error)}
        columns = [str(c) for c in (result.get("columns") or [])]
        rows = [list(r) for r in (result.get("rows") or [])]
        evidence = _warehouse_evidence(dataset_id, ds, database, schema, fact,
                                       {"from_context": False, "rows": rows}, sql)
    if evidence.get("elapsed_ms") is None:
        evidence["elapsed_ms"] = round((_time_mod.monotonic() - t0) * 1000, 1)
    return {"ok": True, "dataset_id": dataset_id, "columns": columns, "rows": rows, "evidence": evidence,
            "duration_ms": round((_time_mod.monotonic() - t0) * 1000, 1)}


def _execute_dataset_query(sql: str, database: str,
                           timeout_seconds: Optional[float] = None) -> Dict[str, Any]:
    """Execute DLM build SQL through the dataset's registered query plane.

    Native Kaveon catalogs are served by the Engine HTTP bridge and do not have
    a database.pool connection string. External SQL sources continue through
    the existing connection pool, bounded by `timeout_seconds` (default: the
    build bound) so one table cannot monopolise a shared server.
    """
    source = _native_catalog(database)
    if not source:
        return pool.execute_query(sql, database,
                                  timeout_seconds=timeout_seconds or _BUILD_QUERY_TIMEOUT_SECONDS)

    from services.engine_bridge import execute
    # Engine sessions require a schema even when the table reference itself is
    # schema-qualified. DLM-generated scans consistently put the schema on the
    # first FROM relation, so recover it without widening every helper's
    # call signature.
    # The Engine parser currently preserves ANSI identifier quotes as part of
    # a catalog/schema lookup (for example, it searches for `"public"`). DLM
    # identifiers come from registered metadata and are restricted to ordinary
    # identifier characters, so normalize those quotes for the native path.
    engine_sql = re.sub(r'"([A-Za-z_][A-Za-z0-9_]*)"', r'\1', sql)
    # ANALYZE names its relation directly; every other build statement names
    # it after FROM. Without a schema the Engine resolves against `default`.
    schema_match = re.search(
        r'\b(?:FROM|ANALYZE)\s+(?:"([^"]+)"|([A-Za-z_][A-Za-z0-9_]*))\s*\.',
        engine_sql,
        re.IGNORECASE,
    )
    schema = (schema_match.group(1) or schema_match.group(2)) if schema_match else None
    result = execute(
        engine_sql, source["engine_catalog"], "kaveon-system", "Admin", schema,
        timeout=timeout_seconds or _BUILD_QUERY_TIMEOUT_SECONDS,
    )
    raw_columns = result.get("columns") or []
    columns = [
        column.get("name", "") if isinstance(column, dict) else str(column)
        for column in raw_columns
    ]
    rows = result.get("data") or result.get("rows") or []
    return {
        "columns": columns,
        "rows": rows,
        "rows_objects": [dict(zip(columns, row)) for row in rows],
        "row_count": len(rows),
    }


def _estimate_distinct(n_distinct: Any, row_count: Any) -> Optional[float]:
    """Convert a pg_stats n_distinct into an absolute distinct-count estimate.
    Postgres encodes it two ways: a positive value is the estimated count; a
    negative value is the count as a *fraction of rows* (e.g. -0.2 => 20% of
    rows, -1 => every row unique). Returns None when unknown."""
    if not isinstance(n_distinct, (int, float)):
        return None
    if n_distinct >= 0:
        return float(n_distinct)
    rows = 0
    try:
        rows = float(row_count or 0)
    except Exception:
        rows = 0
    return abs(n_distinct) * rows


def _analyze_tables(database: str, schema: str, tables: List[str]) -> None:
    """Best-effort ANALYZE through the catalog's own query plane.

    PostgreSQL refreshes pg_stats; native catalogs ask Kaveon Engine to persist
    snapshot-bound statistics. Other external engines are left untouched.
    """
    native = bool(_native_catalog(database))
    if native:
        from services.engine_bridge import native_analyze_supported
        if not native_analyze_supported():
            return
    if not native and not profiler.supports_database(database):
        return
    for tbl in tables:
        t = (tbl or "").strip()
        if not t:
            continue
        sfx = f'"{schema}"."{t}"' if schema else f'"{t}"'
        try:
            _execute_dataset_query(f"ANALYZE {sfx}", database)
        except Exception:
            continue


def _dataset_tables(columns: List[dict], dimensions: List[dict], fact_table: Optional[str]) -> List[str]:
    tables = set()
    if fact_table:
        tables.add(fact_table.strip())
    for c in columns:
        t = (c.get("table_name") or "").strip()
        if t:
            tables.add(t)
    for d in dimensions:
        t = (d.get("dimension_table") or d.get("table_name") or "").strip()
        if t:
            tables.add(t)
    return sorted(tables)


def _dim_key_columns(dimensions: List[dict]) -> Dict[str, Optional[str]]:
    """Map a dimension's table -> its join/surrogate key column, so the value
    index can filter on the key rather than the label when they differ."""
    out: Dict[str, Optional[str]] = {}
    for d in dimensions:
        tbl = (d.get("dimension_table") or d.get("table_name") or "").strip()
        if tbl:
            out[tbl] = d.get("join_key") or d.get("fact_key")
    return out


def _synonyms_for(name: str) -> List[str]:
    n = (name or "").lower().strip()
    if not n:
        return []
    tokens = set(n.split())
    for head, syns in _SEED_SYNONYMS.items():
        if head in tokens or n in syns:
            return sorted(set([head, *syns]) - {n})
    return []


# --------------------------------------------------------------------------- #
# per-dataset context spec — the curatable "model context"                     #
#   suggested  (auto, in manifest)  ⊕  curation (human overrides, own column)   #
#   = effective spec used by the matchers, precompute, and the editor UI.       #
# --------------------------------------------------------------------------- #

_SPEC_CACHE: Dict[str, dict] = {}


def _suggest_spec(columns: List[dict], metrics: List[dict], shape: Optional[dict] = None,
                  engine: bool = False, facts: Optional["auto_curation.TableFacts"] = None) -> dict:
    """Auto-derive a starter context spec at generate time. The user edits this
    on the context page; edits persist separately.

    When the Engine has a statistics record for the table (`facts`), the spec
    is *derived* rather than guessed: distinct counts decide dimension vs
    measure vs identifier, KLL quantiles decide a measure's outlier-safe range,
    null counts decide optionality, and the temporal column's bounds decide the
    time dimension, its grain, and what "current" means — the maximum date in
    the data, not today. A declared shape wins over all of it. Every element
    carries the evidence it came from (`dlm/curation.py`).

    Without a record — a warehouse dataset, or a table never analyzed — this
    falls back to the original name-and-type heuristic: aliases from the seed
    lexicon, additivity inferred from the aggregate, every dimension
    precomputed by default. Over an Engine table the declared shape is still
    the authority on additivity: a measure declared `count_distinct` is
    non-additive and marked `approximate` (the cube holds it as a sketch and
    the Engine states the error); the spec also carries the dataset's freshness
    policy — `cached` lets the Engine's result cache answer a repeated
    statement, `live` bypasses it."""
    if facts is not None and facts.known():
        return auto_curation.derive(columns, metrics, facts, engine=engine,
                               synonyms=_synonyms_for, distinct_expr=_distinct_col)
    ms: Dict[str, dict] = {}
    for i, m in enumerate(metrics):
        name = m.get("name") or m.get("metric_name")
        if not name:
            continue
        expr = (m.get("expression") or "")
        # non-additive: distinct counts and averages can't be summed across a breakdown
        distinct = bool(re.search(r"\bDISTINCT\b", expr, re.I))
        additive = not (distinct or re.search(r"\bAVG\s*\(", expr, re.I))
        ms[name] = {
            "display_name": name,
            "aliases": _synonyms_for(name),
            "additive": additive,
            "default": (i == 0),
        }
        if engine and distinct:
            ms[name]["approximate"] = True
    ds: Dict[str, dict] = {}
    for c in columns:
        if not c.get("is_dimension"):
            continue
        col = (c.get("column_name") or c.get("name") or "").strip()
        if not col:
            continue
        ds[col] = {
            "display_name": c.get("display_name") or col,
            "aliases": _synonyms_for(col),
            "precompute": True,
            "top_n": 500,
        }
    spec: Dict[str, Any] = {"metrics": ms, "dimensions": ds, "value_aliases": {}}
    if engine:
        spec["freshness_policy"] = "cached"
    return spec


def _merge_spec(suggested: dict, curated: dict) -> dict:
    """Overlay human curation on the auto-derived spec.

    The merge is what makes a regenerate idempotent *and* non-destructive:
    every **derived** field (cardinality, null counts, ranges, evidence, the
    time dimension's bounds and grain) is replaced by what the record now
    says, and every **curated** field (display name, aliases, additivity, the
    default metric, whether an element is hidden or precomputed, how deep the
    value index goes) survives untouched. An element the curator edited is
    marked `curated: [fields]` so the editor can show what is theirs.

    Curation on an element the table no longer has is dropped rather than
    resurrecting a column that is gone; curation on a *field* the record owns
    (`cardinality`, `evidence`, …) is ignored rather than letting a stale
    hand-typed number stand in for the statistic."""
    out: Dict[str, Any] = {"metrics": {}, "dimensions": {}, "value_aliases": {}}
    for kind in ("metrics", "dimensions"):
        base = suggested.get(kind) or {}
        over = curated.get(kind) or {}
        for key, val in base.items():
            entry = dict(val)
            o = over.get(key) or {}
            applied: List[str] = []
            if "aliases" in o:
                # curated list is authoritative (WYSIWYG editor pre-fills from
                # effective, so this supports removing a suggested alias too)
                entry["aliases"] = sorted(set(o.get("aliases") or []))
                applied.append("aliases")
            for f in auto_curation.CURATABLE_FIELDS:
                if f in o:
                    entry[f] = o[f]
                    applied.append(f)
            if applied:
                entry["curated"] = sorted(set(applied))
            out[kind][key] = entry
    va = dict(suggested.get("value_aliases") or {})
    va.update(curated.get("value_aliases") or {})
    out["value_aliases"] = va
    policy = curated.get("freshness_policy") or suggested.get("freshness_policy")
    if policy:
        out["freshness_policy"] = policy
    # Derived-only sections: always the record's word, refreshed on every
    # regenerate, never overwritten by curation.
    for section in ("identifiers", "time", "rows", "derived_from"):
        if suggested.get(section) is not None:
            out[section] = suggested[section]
    # default metric: explicit curation wins, else the one flagged default, else first
    dflt = curated.get("default_metric")
    if dflt and dflt not in out["metrics"]:
        dflt = None
    if not dflt:
        for k, v in out["metrics"].items():
            if v.get("default"):
                dflt = k
                break
    # No last-resort "first metric". Position says nothing about which measure a
    # dataset is about, and a derived spec deliberately leaves this unset when
    # its statistics do not separate the candidates -- crowning the first one
    # here would put the arbitrary answer back after the derivation removed it.
    out["default_metric"] = dflt
    return out


def _effective_spec(dataset_id: str) -> dict:
    """Suggested ⊕ curation for a dataset, cached in-memory (invalidated on regen
    and on save). Empty spec when no artifact exists."""
    serving = _RETIREMENT_SERVING.get()
    if serving is not None:
        artifact = _serving_artifact(dataset_id) or {}
        context = artifact.get("compiled_context") or {}
        return _merge_spec((artifact.get("manifest") or {}).get("context_spec") or {},
                           context.get("curation") or {})
    if dataset_id in _SPEC_CACHE:
        return _SPEC_CACHE[dataset_id]
    state = _RETIREMENT_BUILD.get()
    if state is not None:
        suggested = state.manifest.get("context_spec") or {}
        eff = _merge_spec(suggested, state.curation)
        _SPEC_CACHE[dataset_id] = eff
        return eff
    ensure_tables()
    row = meta.query_one(
        "SELECT manifest, curation FROM dlm_artifact WHERE dataset_id = @param0", [dataset_id]) or {}
    manifest = _loads(row.get("manifest")) or {}
    suggested = manifest.get("context_spec") or {}
    curation = _loads(row.get("curation")) or {}
    eff = _merge_spec(suggested, curation)
    _SPEC_CACHE[dataset_id] = eff
    return eff


def _alias_index(spec: dict, kind: str) -> Dict[str, List[str]]:
    """normalized name -> curated aliases, for the ask-time matchers."""
    idx: Dict[str, List[str]] = {}
    for name, v in (spec.get(kind) or {}).items():
        al = v.get("aliases") or []
        if al:
            idx[_normalize(name)] = al
    return idx


def _syn(name: str, extra: Optional[Dict[str, List[str]]] = None) -> List[str]:
    """Global seed synonyms for a column/metric name, plus any per-dataset curated
    aliases for it. This is what makes the lexicon dataset-specific."""
    base = set(_synonyms_for(name))
    if extra:
        base |= set(extra.get(_normalize(name), []))
    return list(base)


def get_context_spec(dataset_id: str, actor: Optional[str] = None,
                     role: str = "Viewer") -> Dict[str, Any]:
    """Effective context spec (suggested ⊕ curation) for the curation editor, with
    the raw pieces so the UI can show default vs edited and offer a reset."""
    if not actor:
        raise RuntimeError("PostgreSQL-free DLM context reads require actor identity")
    artifact = get_dlm(str(dataset_id), actor, role)
    if not artifact:
        return {"ok": False, "reason": "no_artifact", "dataset_id": str(dataset_id)}
    context = artifact.get("compiled_context") or {}
    suggested = (artifact.get("manifest") or {}).get("context_spec") or {}
    curation = context.get("curation") or {}
    return {"ok": True, "dataset_id": str(dataset_id),
            "dataset_name": (artifact.get("manifest") or {}).get("name"),
            "status": artifact.get("status"), "built_at": artifact.get("built_at"),
            "suggested": suggested, "curation": curation,
            "effective": _merge_spec(suggested, curation)}


def vocabulary_queue(actor: Optional[str] = None, role: str = "Viewer") -> Dict[str, Any]:
    """The words readers asked that their dataset could not place, with what
    each one could be mapped to.

    One row per word per dataset, most asked first, carrying the measures and
    dimensions it might mean so a curator can answer it without leaving the
    page. Only datasets the caller can see, and only words no one has already
    dismissed.
    """
    if not actor:
        return {"terms": 0, "datasets": 0, "gaps": [],
                "skipped": "a PostgreSQL-free read needs a caller identity"}
    if _RETIREMENT_SERVING.get() is None:
        return _with_serving_identity(actor, role, lambda: vocabulary_queue(actor, role))
    visible: Dict[str, dict] = {}
    dismissed: Dict[str, List[str]] = {}
    for artifact in _serving_artifacts():
        dataset_id = str((artifact or {}).get("dataset_id") or "")
        if not dataset_id:
            continue
        visible[dataset_id] = artifact or {}
        curation = ((artifact or {}).get("compiled_context") or {}).get("curation") or {}
        dismissed[dataset_id] = list(curation.get("dismissed_terms") or [])
    rows = vocabulary_gaps.gaps(visible.keys(), dismissed)
    for row in rows:
        artifact = visible.get(row["dataset_id"]) or {}
        manifest = artifact.get("manifest") or {}
        row["dataset_name"] = manifest.get("name")
        spec = _merge_spec(manifest.get("context_spec") or {},
                           (artifact.get("compiled_context") or {}).get("curation") or {})
        # What this word could be mapped to. Offered in full rather than
        # guessed at: a word the router could not place is exactly the word no
        # automatic suggestion should be trusted on.
        row["measures"] = sorted((spec.get("metrics") or {}).keys())
        row["dimensions"] = sorted((spec.get("dimensions") or {}).keys())
        row["closest"] = _near_names(row["term"], row["measures"] + row["dimensions"], None)
    return {"terms": len(rows), "datasets": len({r["dataset_id"] for r in rows}),
            "gaps": rows,
            "note": "Observations are held in this API process and are lost on a restart; "
                    "a mapping or a dismissal is durable."}


def resolve_vocabulary_gap(dataset_id: str, term: str, kind: Optional[str] = None,
                           name: Optional[str] = None, dismiss: bool = False,
                           actor: Optional[str] = None,
                           role: str = "Analyst") -> Dict[str, Any]:
    """Answer one word of the queue, durably.

    A mapping is an alias on the element it names -- the same curation a human
    would type on the context page, written the same way, so it needs no new
    storage and takes effect on the next question: an alias joins the
    dataset's vocabulary, which is both what the router matches against and
    what decides whether a word can be placed at all.

    A dismissal records the word as judged rather than deleting it, because the
    observation ledger does not survive a restart and the judgement must.
    Dismissing does not make the word answerable -- a question using it is
    still refused, which is correct; it only stops the queue asking again.
    """
    term = str(term or "").strip().lower()
    if not term:
        return {"ok": False, "reason": "no_term"}
    if not actor:
        return {"ok": False, "reason": "no_identity"}
    spec = get_context_spec(str(dataset_id), actor, role)
    if not spec.get("ok"):
        return {"ok": False, "reason": spec.get("reason", "no_artifact")}
    curation = dict(spec.get("curation") or {})
    if dismiss:
        existing = [str(t) for t in (curation.get("dismissed_terms") or [])]
        curation["dismissed_terms"] = sorted(set(existing) | {term})
    else:
        if kind not in ("metric", "dimension") or not name:
            return {"ok": False, "reason": "no_target"}
        group = "metrics" if kind == "metric" else "dimensions"
        effective = (spec.get("effective") or {}).get(group) or {}
        if name not in effective:
            return {"ok": False, "reason": "unknown_target", "target": name}
        elements = dict(curation.get(group) or {})
        element = dict(elements.get(name) or {})
        # The aliases already in force, not only the curated ones: curation
        # replaces rather than extends, so writing back just the curated set
        # would silently drop the derived synonyms.
        aliases = list((effective.get(name) or {}).get("aliases") or [])
        element["aliases"] = sorted({a.lower() for a in aliases} | {term})
        elements[name] = element
        curation[group] = elements
    saved = save_curation(str(dataset_id), curation, actor, role)
    if not saved.get("ok"):
        return saved
    vocabulary_gaps.forget(dataset_id, term)
    return {"ok": True, "dataset_id": str(dataset_id), "term": term,
            "dismissed": bool(dismiss),
            "mapped_to": None if dismiss else {"kind": kind, "name": name},
            "needs_regenerate": saved.get("needs_regenerate", False)}


def save_curation(dataset_id: str, curation: Any, actor: Optional[str] = None,
                  role: str = "Viewer") -> Dict[str, Any]:
    """Persist human curation overrides. Alias / display / default / value-alias edits
    take effect immediately (caches invalidated). Breakdown / depth edits change what
    is precomputed, so those need a regenerate — flagged as ``needs_regenerate``.

    The caller's `role` is carried through to the publish, which allows an
    Admin to curate a dataset they do not own. Without it every curation
    published as a Viewer, and a seeded dataset -- owned by `system`, which
    nobody can sign in as -- could not be curated by anyone at all: the save
    failed with "Only the dataset owner or an Admin can publish its DLM
    generation", on the context editor as well as here.
    """
    if not actor:
        raise RuntimeError("PostgreSQL-free DLM curation requires actor identity")
    artifact = get_dlm(str(dataset_id), actor, "Admin")
    if not artifact:
        return {"ok": False, "reason": "no_artifact"}
    context = artifact.get("compiled_context")
    if not isinstance(context, dict):
        raise RuntimeError("Compiled DLM context is unavailable for curation")
    clean = _sanitize_curation(curation)
    previous = context.get("curation") or {}
    # Curation replaces rather than merges, which is what makes the editor
    # WYSIWYG -- a suggested alias it did not send back is one the curator
    # removed. Dismissed words are the exception: no editor shows them, so an
    # editor save carrying none of them means "I was not asked about these",
    # not "clear them". A caller that means to clear them sends an empty list.
    if "dismissed_terms" not in (curation if isinstance(curation, dict) else {}):
        if previous.get("dismissed_terms"):
            clean["dismissed_terms"] = list(previous["dismissed_terms"])
    from services import dlm_generation_cutover
    next_payload = {key: value for key, value in artifact.items() if key != "version"}
    next_payload["built_at"] = _now_iso()
    next_payload["compiled_context"] = {**context, "curation": clean}
    dlm_generation_cutover.publish(next_payload, actor, role)
    suggested = (artifact.get("manifest") or {}).get("context_spec") or {}
    _SPEC_CACHE.pop(str(dataset_id), None)
    return {"ok": True, "dataset_id": str(dataset_id),
            "needs_regenerate": _curation_affects_precompute(previous, clean),
            "effective": _merge_spec(suggested, clean)}


def _sanitize_curation(c: Any) -> Dict[str, Any]:
    """Whitelist + coerce a curation payload so only known shapes are persisted."""
    c = c if isinstance(c, dict) else {}
    out: Dict[str, Any] = {}
    for kind in ("metrics", "dimensions"):
        src = c.get(kind)
        if not isinstance(src, dict):
            continue
        d: Dict[str, Any] = {}
        for key, v in src.items():
            if not isinstance(v, dict):
                continue
            e: Dict[str, Any] = {}
            if isinstance(v.get("aliases"), list):
                e["aliases"] = [str(a).strip().lower() for a in v["aliases"] if str(a).strip()][:50]
            if v.get("display_name") is not None:
                e["display_name"] = str(v["display_name"])[:120]
            for f in ("additive", "default", "precompute", "hidden", "approximate"):
                if f in v:
                    e[f] = bool(v[f])
            if "top_n" in v:
                try:
                    e["top_n"] = max(1, min(5000, int(v["top_n"])))
                except Exception:
                    pass
            if e:
                d[str(key)] = e
        if d:
            out[kind] = d
    va = c.get("value_aliases")
    if isinstance(va, dict):
        cleaned = {str(k).strip().lower(): str(val) for k, val in va.items()
                   if str(k).strip() and val is not None}
        if cleaned:
            out["value_aliases"] = cleaned
    if c.get("default_metric"):
        out["default_metric"] = str(c["default_metric"])
    if c.get("freshness_policy") in ("cached", "live"):
        out["freshness_policy"] = c["freshness_policy"]
    # Words a curator judged to be noise rather than missing vocabulary. A
    # judgement, so it is curation and survives a regenerate; bounded, because
    # it is fed by whatever readers typed.
    if isinstance(c.get("dismissed_terms"), list):
        terms = sorted({str(t).strip().lower() for t in c["dismissed_terms"] if str(t).strip()})
        if terms:
            out["dismissed_terms"] = terms[:500]
    return out


def _curation_affects_precompute(prev: dict, new: dict) -> bool:
    """True when a dimension's precompute/depth/hidden changed — the only edits that
    require re-running the (scanning) precompute step."""
    def _shape(spec):
        return {k: (v.get("precompute"), v.get("top_n"), v.get("hidden"))
                for k, v in ((spec or {}).get("dimensions") or {}).items()}
    return _shape(prev) != _shape(new)


def _fingerprint(ds: dict, columns: List[dict], dimensions: List[dict], metrics: List[dict],
                 shape: Optional[dict] = None) -> str:
    payload = {
        "name": ds.get("dataset_name") or ds.get("name"),
        "fact": ds.get("table_name") or ds.get("fact_table"),
        "schema": ds.get("schema_name"),
        "date_column": ds.get("date_column"),
        "source": datasets_svc.source_binding(ds.get("source")),
        "shape": shape,
        "columns": sorted([(c.get("table_name"), c.get("column_name") or c.get("name"),
                            c.get("data_type"), bool(c.get("is_dimension")), bool(c.get("is_metric")))
                           for c in columns]),
        "dimensions": sorted([(d.get("dimension_table") or d.get("table_name"),
                               d.get("join_key"), d.get("fact_key")) for d in dimensions]),
        "metrics": sorted([(m.get("name") or m.get("metric_name"), m.get("expression"),
                            m.get("metric_type")) for m in metrics]),
    }
    blob = json.dumps(payload, sort_keys=True, default=str)
    return hashlib.sha256(blob.encode("utf-8")).hexdigest()


def _value_hit(r: dict) -> Dict[str, Any]:
    ek = r.get("element_key") or ""
    parts = ek.split(".")
    column = parts[-1] if parts else None
    return {
        "element_key": ek,
        "column": column,
        "value": r.get("value_text"),
        "key_column": r.get("key_column") or column,
        "key_value": r.get("key_value"),
        "freq": r.get("freq"),
    }


def _value_count(dataset_id: str) -> int:
    if _RETIREMENT_SERVING.get() is not None:
        artifact = _serving_artifact(dataset_id) or {}
        return len((artifact.get("compiled_context") or {}).get("values") or [])
    row = meta.query_one(
        "SELECT COUNT(*) AS n FROM dlm_value_index WHERE dataset_id = @param0", [dataset_id]
    )
    try:
        return int((row or {}).get("n") or 0)
    except Exception:
        return 0


def _normalize(s: Any) -> str:
    if s is None:
        return ""
    t = unicodedata.normalize("NFKD", str(s))
    t = "".join(ch for ch in t if not unicodedata.combining(ch))
    return t.lower().strip()


_TOKEN_RE = re.compile(r"[a-z0-9]+")


def _tokenize(s: Any) -> List[str]:
    return [t for t in _TOKEN_RE.findall(_normalize(s)) if len(t) > 1]


def _stem(word: str) -> str:
    """Lightweight suffix stripper — no dependencies. Covers the common English
    inflections that cause misses in token matching (exports→export, selling→sell)."""
    w = word.lower()
    if len(w) <= 3:
        return w
    if w.endswith("ies") and len(w) > 4:
        return w[:-3] + "y"
    if w.endswith("tion") or w.endswith("sion"):
        return w[:-3] + "e" if len(w) > 6 else w[:-4]
    for suffix in ("ment", "ness", "able", "ible", "ful", "less", "ous", "ive",
                    "ity", "ing", "ation"):
        if w.endswith(suffix) and len(w) - len(suffix) >= 3:
            root = w[:-len(suffix)]
            if suffix == "ing" and root.endswith(root[-1]) and len(root) > 2:
                root = root[:-1]  # selling -> sell
            return root
    if w.endswith("ed") and len(w) > 4:
        return w[:-2] if not w[-3] == w[-4] else w[:-3]
    if w.endswith("er") and len(w) > 4:
        return w[:-2]
    if w.endswith("es") and len(w) > 4:
        return w[:-2]
    if w.endswith("s") and not w.endswith("ss") and len(w) > 3:
        return w[:-1]
    return w


def _expand_tokens(tokens: set) -> set:
    """Expand a token set with stems and seed synonyms for broader matching."""
    expanded = set(tokens)
    for t in tokens:
        st = _stem(t)
        expanded.add(st)
        syns = _synonyms_for(t)
        if not syns:
            syns = _synonyms_for(st)
        for s in syns:
            expanded.update(_tokenize(s))
    return expanded


def _loads(v: Any) -> Any:
    if v is None:
        return None
    if isinstance(v, (dict, list)):
        return v
    try:
        return json.loads(v)
    except Exception:
        return None


def _parse_pg_array(raw: Any) -> List[str]:
    """Parse a Postgres text-array literal like ``{Anthropic,OpenAI,"Big, Co"}``
    into a Python list. Handles double-quoted elements containing commas."""
    if raw is None:
        return []
    s = str(raw).strip()
    if not s or s in ("{}", "[]"):
        return []
    if s.startswith("{") and s.endswith("}"):
        s = s[1:-1]
    out: List[str] = []
    for m in re.finditer(r'"((?:[^"\\]|\\.)*)"|([^,]+)', s):
        if m.group(1) is not None:
            out.append(m.group(1).replace('\\"', '"').replace("\\\\", "\\"))
        else:
            val = m.group(2).strip()
            if val:
                out.append(val)
    return out


def _parse_pg_floats(raw: Any) -> List[float]:
    if raw is None:
        return []
    s = str(raw).strip().strip("{}[]")
    if not s:
        return []
    out: List[float] = []
    for part in s.split(","):
        try:
            out.append(float(part.strip()))
        except Exception:
            out.append(0.0)
    return out
