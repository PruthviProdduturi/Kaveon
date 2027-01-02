//! The differential sweep as a gate: the statements of
//! `scripts/differential-cases.py`, run against the same rows held in two
//! Parquet encodings — an Arrow dictionary schema for every text column,
//! and plain UTF-8 — through the node-local planner, again against the
//! plain rows held as one file and as a directory of three files, again
//! against the same rows held as a Hive-partitioned directory
//! (`region=…/industry=…/`, the keys read from the paths) and as one file
//! of the same column order, again against the same rows as a clustered
//! directory (`ClusteredParquetWriter`: sorted by country and event date,
//! small row groups, page index, Bloom filters), and through the
//! distributed planner's fragments executed in this process as a
//! three-worker cluster would run them — for the dictionary file, the
//! partitioned directory and the clustered directory. Any divergence is an Engine defect, whatever the
//! cluster later says. The encodings exercise different operator paths
//! (dictionary-aware predicates, coded folds, the columnar aggregate's
//! arena keys) against one truth; the layouts exercise the directory
//! reader (listing, file assignment, per-file pruning, partition columns
//! and partition pruning) and the clustered layout's pruning (row groups a
//! filter skips, pages the offset index skips) against the single-file
//! reader; the fragment path exercises the stage planner, the exchanges
//! and the fragment compiler.
//!
//! A second sweep holds the cube to the row path: every statement the
//! cube answers over the events directory (declared shape, cube built by
//! the storage builder) equals the scanned answer — exactly for the row
//! count and the additive measures, bit-identically for the distinct
//! sketches against `APPROX_COUNT_DISTINCT`, and within the sketch's
//! error against the exact `COUNT(DISTINCT)`.
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::path::PathBuf;
use std::sync::Arc;

use arrow::array::{
    Array, ArrayRef, AsArray, Date32Array, Date64Array, Decimal128Array, Decimal256Array,
    DictionaryArray, Float32Array, Float64Array, Int8Array, Int16Array, Int32Array, Int64Array,
    StringArray, StringDictionaryBuilder, StructArray, Time32MillisecondArray,
    Time64NanosecondArray, TimestampMicrosecondArray, TimestampSecondArray, UInt8Array,
    UInt16Array, UInt64Array,
};
use arrow::compute::cast;
use arrow::datatypes::{DataType, Field, Int32Type, Schema};
use arrow::record_batch::RecordBatch;
use kaveon_core::{
    AccessPattern, BatchOperator, CatalogManager, CatalogProvider, DataFormat, ExchangeId,
    MemoryCatalog, Partitioning, QueryMemoryPool, Result, StageId, StorageType, TableMeta,
};
use kaveon_sql::logical_plan::LogicalPlan;
use kaveon_storage::{
    ClusteredParquetWriter, ClusteringLayout, FileNaming, LocalDirectorySink, ScanPartition,
};
use parquet::arrow::ArrowWriter;
use parquet::file::properties::WriterProperties;

use crate::fragment_exec::{
    ExchangeBatches, ExchangeInputProvider, ExchangeOutputBatches, execute_fragment_with_memory,
};

/// The exchange inputs of one task: the batches every producer task
/// wrote to the partition this task consumes.
struct TaskInputs {
    inputs: HashMap<ExchangeId, ExchangeBatches>,
}

impl ExchangeInputProvider for TaskInputs {
    fn read(&self, exchange_id: &ExchangeId) -> Result<ExchangeBatches> {
        self.inputs
            .get(exchange_id)
            .map(|input| ExchangeBatches {
                schema: input.schema.clone(),
                batches: input.batches.clone(),
            })
            .ok_or_else(|| {
                kaveon_core::KaveonError::Execution(format!(
                    "exchange {exchange_id} was not produced before its consumer ran"
                ))
            })
    }
}

/// Execute `plan` as a coordinator would across `workers` workers, in
/// this process: every stage's tasks run through the fragment executor
/// in dependency order, and each task's exchange outputs are routed to
/// the consuming tasks as the orchestrator routes them — output
/// partition `p` of every producer to consumer task `p`, a broadcast or
/// single output to every consumer. The root stage's result batches come
/// back. This is the fragment path without the network: the stage
/// planner, the fragment compiler and every operator a worker runs.
pub(crate) fn execute_distributed(
    query: &str,
    plan: &LogicalPlan,
    manager: &CatalogManager,
    workers: usize,
    pool: &QueryMemoryPool,
) -> Result<Vec<RecordBatch>> {
    let graph = crate::planner::build_stage_graph(query, plan, workers)?;
    let fragments = crate::planner::build_executable_fragments(query, plan, manager, workers)?;
    execute_fragments(&graph, &fragments, manager, pool).map(|run| run.batches)
}

/// What an in-process distributed run hands back: the root stage's rows
/// and every task's scan metrics, in execution order.
pub(crate) struct DistributedRun {
    pub batches: Vec<RecordBatch>,
    pub scan_metrics: Vec<kaveon_storage::ScanMetrics>,
}

/// [`execute_distributed`] over fragments already built — for a test that
/// changes the table between planning and execution, or builds them under
/// other options.
pub(crate) fn execute_fragments(
    graph: &kaveon_core::StageGraph,
    fragments: &BTreeMap<StageId, kaveon_core::ExecutableFragment>,
    manager: &CatalogManager,
    pool: &QueryMemoryPool,
) -> Result<DistributedRun> {
    let mut produced: HashMap<ExchangeId, Vec<ExchangeOutputBatches>> = HashMap::new();
    let mut done: Vec<StageId> = Vec::new();
    let mut results = Vec::new();
    let mut scan_metrics = Vec::new();
    while done.len() < graph.stages.len() {
        let stage = graph
            .stages
            .iter()
            .find(|stage| {
                !done.contains(&stage.id)
                    && graph
                        .exchanges
                        .iter()
                        .filter(|exchange| exchange.target_stage == stage.id)
                        .all(|exchange| done.contains(&exchange.source_stage))
            })
            .ok_or_else(|| {
                kaveon_core::KaveonError::Execution("the stage graph has a cycle".into())
            })?;
        let fragment = fragments
            .get(&stage.id)
            .ok_or_else(|| kaveon_core::KaveonError::Execution("stage without fragment".into()))?;
        for task in 0..stage.task_count {
            let mut inputs = HashMap::new();
            for exchange in graph
                .exchanges
                .iter()
                .filter(|exchange| exchange.target_stage == stage.id)
            {
                let partition = match exchange.partitioning {
                    Partitioning::Single | Partitioning::Broadcast => 0,
                    Partitioning::Hash { .. } | Partitioning::RoundRobin { .. } => task,
                };
                let outputs = produced.get(&exchange.id).ok_or_else(|| {
                    kaveon_core::KaveonError::Execution(format!(
                        "exchange {} has no producer output",
                        exchange.id
                    ))
                })?;
                let schema = outputs
                    .first()
                    .map(|output| output.schema.clone())
                    .ok_or_else(|| {
                        kaveon_core::KaveonError::Execution(format!(
                            "exchange {} has no producer",
                            exchange.id
                        ))
                    })?;
                let batches = outputs
                    .iter()
                    .flat_map(|output| {
                        output
                            .partitions
                            .get(partition)
                            .cloned()
                            .unwrap_or_default()
                    })
                    .collect();
                inputs.insert(exchange.id.clone(), ExchangeBatches { schema, batches });
            }
            let execution = execute_fragment_with_memory(
                fragment,
                manager,
                &TaskInputs { inputs },
                ScanPartition::new(task, stage.task_count)?,
                Some(pool),
            )?;
            for (exchange, output) in execution.exchange_outputs {
                produced.entry(exchange).or_default().push(output);
            }
            if stage.id == graph.root_stage {
                results.extend(execution.result_batches);
            }
            scan_metrics.extend(execution.scan_metrics);
        }
        done.push(stage.id);
    }
    Ok(DistributedRun {
        batches: results,
        scan_metrics,
    })
}

/// (name, statement with {T} for the events table and {U} for users,
/// whether the statement orders its output).
const CASES: &[(&str, &str, bool)] = &[
    (
        "distinct_values",
        "SELECT DISTINCT region FROM {T} ORDER BY region",
        true,
    ),
    (
        "distinct_bracketed_identifier",
        "SELECT DISTINCT [region] FROM {T} ORDER BY [region]",
        true,
    ),
    (
        "distinct_bracketed_numeric_identifier",
        "SELECT DISTINCT [actions] FROM {T} ORDER BY [actions] LIMIT 5",
        true,
    ),
    (
        "tsql_bracket_identifier",
        "SELECT [region] FROM {T} ORDER BY [region], user_id LIMIT 20",
        true,
    ),
    (
        "tsql_character_code_helpers",
        "SELECT user_id, ASCII(country), UNICODE(country), CHAR(actions) FROM {T} ORDER BY user_id, country, actions LIMIT 12",
        true,
    ),
    (
        "tsql_nchar",
        "SELECT user_id, NCHAR(actions) FROM {T} ORDER BY user_id, country, actions LIMIT 12",
        true,
    ),
    (
        "tsql_string_split",
        "SELECT value FROM STRING_SPLIT('alpha,beta,gamma', ',') AS parts(value) ORDER BY value",
        true,
    ),
    (
        "tsql_string_split_ordinal",
        "SELECT value, ordinal FROM STRING_SPLIT('alpha,beta,gamma', ',', 1) AS parts(value, ordinal) ORDER BY ordinal",
        true,
    ),
    (
        "tsql_string_split_row_local_lateral",
        "SELECT value FROM {T} CROSS JOIN LATERAL STRING_SPLIT(CONCAT(country, ',', region), ',') AS parts(value) ORDER BY value LIMIT 20",
        true,
    ),
    (
        "tsql_nullif",
        "SELECT user_id, NULLIF(actions, 0) FROM {T} ORDER BY user_id, actions LIMIT 20",
        true,
    ),
    (
        "tsql_coalesce",
        "SELECT user_id, COALESCE(country, 'unknown'), COALESCE(CAST(NULL AS VARCHAR), country), COALESCE(CAST(NULL AS BIGINT), actions, 0) FROM {T} ORDER BY user_id, actions, country LIMIT 20",
        true,
    ),
    (
        "tsql_round_operation",
        "SELECT user_id, ROUND(CAST(actions AS DOUBLE), 1, 1) FROM {T} ORDER BY user_id, actions LIMIT 20",
        true,
    ),
    (
        "tsql_math_scalar_compatibility",
        "SELECT user_id, ABS(actions - 10), CEILING(CAST(actions AS DOUBLE) / 3), FLOOR(CAST(actions AS DOUBLE) / 3), SIGN(actions - 10), SQRT(CAST(actions AS DOUBLE)) FROM {T} ORDER BY user_id, actions LIMIT 20",
        true,
    ),
    (
        "tsql_power_scalar_compatibility",
        "SELECT user_id, POWER(CAST(actions AS DOUBLE), 2) FROM {T} ORDER BY user_id, actions LIMIT 20",
        true,
    ),
    (
        "tsql_log_exp_scalar_compatibility",
        "SELECT user_id, LOG(CAST(actions AS DOUBLE) + 1), LOG(CAST(actions AS DOUBLE) + 1, 10), LOG10(CAST(actions AS DOUBLE) + 1), EXP(CAST(actions AS DOUBLE) / 10) FROM {T} ORDER BY user_id, actions LIMIT 20",
        true,
    ),
    (
        "tsql_trigonometric_scalar_compatibility",
        "SELECT user_id, SIN(CAST(actions AS DOUBLE) / 10), COS(CAST(actions AS DOUBLE) / 10), TAN(CAST(actions AS DOUBLE) / 10), ASIN(SIN(CAST(actions AS DOUBLE) / 10)), ACOS(COS(CAST(actions AS DOUBLE) / 10)), ATAN(CAST(actions AS DOUBLE) / 10), DEGREES(PI()), RADIANS(180), PI() FROM {T} ORDER BY user_id, actions LIMIT 20",
        true,
    ),
    (
        // `+ 1` keeps the argument away from zero, where the tangent is zero
        // and the cotangent is not finite. That edge is outside the bounded
        // claim, and a case that straddled it would be asserting on an
        // infinity rather than on agreement between the layouts.
        "tsql_cot_scalar_compatibility",
        "SELECT user_id, COT(CAST(actions AS DOUBLE) / 10 + 1) FROM {T} ORDER BY user_id, actions LIMIT 20",
        true,
    ),
    (
        "tsql_atn2_scalar_compatibility",
        "SELECT user_id, ATN2(CAST(actions AS DOUBLE) + 1, CAST(actions AS DOUBLE) + 2) FROM {T} ORDER BY user_id, actions LIMIT 20",
        true,
    ),
    (
        "tsql_string_scalar_compatibility",
        "SELECT user_id, UPPER(country), LOWER(country), REPLACE(country, 'a', 'A') FROM {T} ORDER BY user_id, country, actions LIMIT 20",
        true,
    ),
    (
        "tsql_soundex_difference",
        "SELECT user_id, SOUNDEX(country), DIFFERENCE(country, region) FROM {T} ORDER BY user_id, country, actions LIMIT 20",
        true,
    ),
    (
        "regexp_like_column_predicate",
        "SELECT user_id, REGEXP_LIKE(country, 'a') AS has_a FROM {T} ORDER BY user_id, country, actions LIMIT 20",
        true,
    ),
    (
        "tsql_substring_scalar_compatibility",
        "SELECT user_id, SUBSTRING(country, 1, 2) FROM {T} ORDER BY user_id, country, actions LIMIT 20",
        true,
    ),
    (
        "tsql_parsename_scalar_compatibility",
        "SELECT user_id, PARSENAME(CONCAT(country, '.', region, '.', industry), 1), PARSENAME(CONCAT(country, '.', region, '.', industry), 2), PARSENAME(CONCAT(country, '.', region, '.', industry), 4), PARSENAME(CONCAT(country, '.', region, '.', industry), 5) FROM {T} ORDER BY user_id, country, actions LIMIT 20",
        true,
    ),
    (
        "tsql_parsename_quoted_identifiers",
        "SELECT user_id, PARSENAME('[server].[db.with.dot].[schema].[obj]]ect]', 3), PARSENAME('\"server\".\"database\".\"schema\".\"object\"', 1) FROM {T} ORDER BY user_id, country, actions LIMIT 20",
        true,
    ),
    (
        "tsql_year_month_day_aliases",
        "SELECT user_id, YEAR(event_date), MONTH(event_date), DAY(event_date) FROM {T} ORDER BY user_id, event_date, actions LIMIT 20",
        true,
    ),
    (
        "trino_position_scalar_compatibility",
        "SELECT user_id, POSITION('a' IN country) FROM {T} ORDER BY user_id, country, actions LIMIT 20",
        true,
    ),
    (
        "order_by_dict_desc",
        "SELECT country, region FROM {T} WHERE surface = 'Export' AND event_date = '2026-07-20' ORDER BY country DESC, region LIMIT 5",
        true,
    ),
    (
        "offset_fetch_top_n",
        "SELECT country, region FROM {T} ORDER BY country, region OFFSET 1 ROWS FETCH NEXT 2 ROWS ONLY",
        true,
    ),
    (
        "fetch_with_ties",
        "SELECT country, actions FROM {T} ORDER BY actions DESC, country ASC FETCH FIRST 1 ROW WITH TIES",
        true,
    ),
    (
        "tsql_top_rows",
        "SELECT TOP 10 country, actions FROM {T} ORDER BY actions DESC, country ASC, user_id ASC",
        true,
    ),
    (
        "tsql_top_percent",
        "SELECT TOP 10 PERCENT country, actions FROM {T} ORDER BY actions DESC, country ASC, user_id ASC",
        true,
    ),
    (
        "tsql_top_percent_with_ties",
        "SELECT TOP 10 PERCENT WITH TIES country, actions FROM {T} ORDER BY actions DESC, country ASC, user_id ASC",
        true,
    ),
    (
        "tsql_top_with_ties",
        "SELECT TOP 1 WITH TIES country, actions FROM {T} ORDER BY actions DESC, country ASC",
        true,
    ),
    (
        "tsql_isnull",
        "SELECT TOP 5 ISNULL(country, 'unknown') AS country FROM {T} ORDER BY country",
        true,
    ),
    (
        "tsql_concat_ws",
        "SELECT user_id, CONCAT_WS('-', region, industry, platform) AS label FROM {T} ORDER BY user_id, region, industry, platform LIMIT 12",
        true,
    ),
    (
        "tsql_concat",
        "SELECT user_id, CONCAT(region, '-', industry, '-', platform) AS label FROM {T} ORDER BY user_id, region, industry, platform LIMIT 12",
        true,
    ),
    (
        "tsql_choose",
        "SELECT user_id, CHOOSE(2, region, industry, platform) AS chosen FROM {T} ORDER BY user_id, region, industry, platform LIMIT 12",
        true,
    ),
    (
        "tsql_iif",
        "SELECT user_id, IIF(actions > 10, region, 'small') AS bucket FROM {T} ORDER BY user_id, region, actions LIMIT 12",
        true,
    ),
    (
        "tsql_isnumeric",
        "SELECT TOP 5 ISNUMERIC(actions) AS is_numeric FROM {T} ORDER BY user_id, event_date, actions, country",
        true,
    ),
    (
        "tsql_isjson_constraints",
        "SELECT ISJSON('{\"x\":1}') AS valid_object, ISJSON('[1,2]', ARRAY) AS valid_array, ISJSON('{\"x\":1}', SCALAR) AS object_is_scalar FROM {T} LIMIT 1",
        false,
    ),
    (
        "tsql_count_big",
        "SELECT COUNT_BIG(*) AS row_count FROM {T}",
        true,
    ),
    (
        "tsql_count_big_distinct",
        "SELECT COUNT_BIG(DISTINCT country) AS countries FROM {T}",
        true,
    ),
    (
        "tsql_string_agg_filter",
        "SELECT STRING_AGG(country, ',') FILTER (WHERE actions > 10 AND country = 'Japan') AS countries FROM {T}",
        true,
    ),
    (
        "tsql_string_agg_distinct",
        "SELECT STRING_AGG(DISTINCT country, ',') WITHIN GROUP (ORDER BY country) AS countries FROM {T}",
        false,
    ),
    (
        "tsql_string_agg_within_group",
        "SELECT STRING_AGG(country, ',') WITHIN GROUP (ORDER BY country) AS countries FROM {T}",
        true,
    ),
    (
        "tsql_string_agg_within_group_desc",
        "SELECT STRING_AGG(country, ',') WITHIN GROUP (ORDER BY country DESC) AS countries FROM {T}",
        true,
    ),
    (
        "tsql_listagg",
        "SELECT LISTAGG(country, ',') WITHIN GROUP (ORDER BY country) AS countries FROM {T}",
        true,
    ),
    (
        "tsql_listagg_default_separator",
        "SELECT LISTAGG(country) WITHIN GROUP (ORDER BY country) AS countries FROM {T}",
        true,
    ),
    (
        "tsql_pivot_count_big",
        "SELECT * FROM (SELECT region, surface FROM {T}) src PIVOT (COUNT_BIG(*) FOR surface IN ([Chat], [Export])) p",
        false,
    ),
    (
        "tsql_pivot_count_star",
        "SELECT * FROM (SELECT region, surface FROM {T}) src PIVOT (COUNT(*) FOR surface IN ([Chat], [Export])) p",
        false,
    ),
    (
        "tsql_pivot_count_big_expression",
        "SELECT * FROM (SELECT region, surface, industry FROM {T}) src PIVOT (COUNT_BIG(industry) FOR surface IN ([Chat], [Export])) p",
        false,
    ),
    (
        "tsql_len",
        "SELECT TOP 5 LEN(country) AS country_length FROM {T} ORDER BY country",
        true,
    ),
    (
        "tsql_datalength",
        "SELECT TOP 5 DATALENGTH(country) AS country_bytes FROM {T} ORDER BY country",
        true,
    ),
    (
        "tsql_iif",
        "SELECT TOP 5 IIF(actions > 10, 'high', 'low') AS bucket FROM {T} ORDER BY user_id, event_date, actions, country",
        true,
    ),
    (
        "tsql_charindex",
        "SELECT TOP 5 CHARINDEX('a', country) AS position FROM {T} ORDER BY user_id, event_date, actions, country",
        true,
    ),
    (
        "tsql_charindex_start_location",
        "SELECT TOP 5 CHARINDEX('a', country, 2) AS position FROM {T} ORDER BY user_id, event_date, actions, country",
        true,
    ),
    (
        "tsql_stuff",
        "SELECT TOP 5 STUFF(country, 2, 1, 'X') AS stuffed FROM {T} ORDER BY user_id, event_date, actions, country",
        true,
    ),
    (
        "tsql_patindex",
        "SELECT TOP 5 PATINDEX('%a%', country) AS position FROM {T} ORDER BY user_id, event_date, actions, country",
        true,
    ),
    (
        "tsql_translate",
        "SELECT TOP 5 TRANSLATE(country, 'ae', 'AE') AS translated FROM {T} ORDER BY user_id, event_date, actions, country",
        true,
    ),
    (
        "tsql_replicate",
        "SELECT TOP 5 REPLICATE(country, 2) AS repeated FROM {T} ORDER BY user_id, event_date, actions, country",
        true,
    ),
    (
        "tsql_space",
        "SELECT TOP 5 SPACE(actions - 20) AS padding FROM {T} ORDER BY user_id, event_date, actions, country",
        true,
    ),
    (
        "tsql_string_escape_json",
        "SELECT TOP 5 STRING_ESCAPE(country, 'json') AS escaped FROM {T} ORDER BY user_id, event_date, actions, country",
        true,
    ),
    (
        "tsql_formatmessage",
        "SELECT TOP 5 FORMATMESSAGE('country=%s signed=%i unsigned=%u %%', country, actions, actions) AS message FROM {T} ORDER BY user_id, event_date, actions, country",
        true,
    ),
    (
        "tsql_quotename",
        "SELECT TOP 5 QUOTENAME(country) AS quoted FROM {T} ORDER BY user_id, event_date, actions, country",
        true,
    ),
    (
        "tsql_quotename_double_quote",
        "SELECT TOP 5 QUOTENAME(country, '\"') AS quoted FROM {T} ORDER BY user_id, event_date, actions, country",
        true,
    ),
    (
        "tsql_eomonth",
        "SELECT TOP 5 EOMONTH(event_date) AS month_end, EOMONTH(event_date, 2) AS shifted_month_end, EOMONTH(event_date, actions - 20) AS row_local_month_end FROM {T} ORDER BY user_id, event_date, actions, country",
        true,
    ),
    (
        "tsql_at_time_zone_fixed_offset",
        "SELECT TOP 5 CAST(event_date AS TIMESTAMP) AT TIME ZONE '+05:30' AS event_time FROM {T} ORDER BY user_id, event_date, actions, country",
        true,
    ),
    (
        "tsql_datefromparts",
        "SELECT TOP 5 DATEFROMPARTS(DATEPART(yyyy, event_date), DATEPART(mm, event_date), DATEPART(dd, event_date)) AS rebuilt FROM {T} ORDER BY event_date",
        true,
    ),
    (
        "tsql_datetimefromparts",
        "SELECT TOP 5 DATETIMEFROMPARTS(DATEPART(yyyy, event_date), DATEPART(mm, event_date), DATEPART(dd, event_date), 12, 34, 56, 789) AS rebuilt FROM {T} ORDER BY event_date",
        true,
    ),
    (
        "tsql_smalldatetimefromparts",
        "SELECT TOP 5 SMALLDATETIMEFROMPARTS(DATEPART(yyyy, event_date), DATEPART(mm, event_date), DATEPART(dd, event_date), 12, 34) AS rebuilt FROM {T} ORDER BY event_date",
        true,
    ),
    (
        "tsql_datetime2fromparts",
        "SELECT TOP 5 DATETIME2FROMPARTS(DATEPART(yyyy, event_date), DATEPART(mm, event_date), DATEPART(dd, event_date), 12, 34, 56, 789123, 6) AS rebuilt FROM {T} ORDER BY event_date",
        true,
    ),
    (
        "tsql_timefromparts",
        "SELECT TOP 5 TIMEFROMPARTS(12, 34, 56, 789, 3) AS rebuilt FROM {T} ORDER BY event_date",
        true,
    ),
    (
        "tsql_time_cast",
        "SELECT TOP 5 CAST('12:34:56.789' AS TIME) AS parsed_time, TRY_CAST(country AS TIME) AS maybe_time, CONVERT(TIME, '12:34:56.789') AS converted_time, TRY_CONVERT(TIME, country) AS maybe_converted FROM {T} ORDER BY event_date",
        true,
    ),
    (
        "tsql_time_convert_styles",
        "SELECT TOP 5 TRY_CONVERT(TIME, CASE WHEN user_id % 2 = 0 THEN '12:34:56' ELSE 'bad' END, 108) AS hms, TRY_CONVERT(TIME, CASE WHEN user_id % 2 = 0 THEN '12:34:56:789' ELSE 'bad' END, 114) AS millis, CONVERT(TIME, '12:34:56', 8) AS literal_hms FROM {T} ORDER BY user_id, event_date",
        true,
    ),
    (
        "tsql_time_dateadd",
        "SELECT TOP 5 DATEADD(hour, user_id, CAST('23:30:00' AS TIME)) AS shifted_hours, DATEADD(millisecond, actions, CAST('23:59:59.999000' AS TIME)) AS shifted_millis, DATEADD(microsecond, user_id, CAST('23:59:59.999999' AS TIME)) AS shifted_micros FROM {T} ORDER BY user_id, event_date, actions, country",
        true,
    ),
    (
        "tsql_sized_text_cast",
        "SELECT TOP 5 CAST(country AS VARCHAR(4)) AS short_name, CAST(country AS CHAR(8)) AS fixed_name, TRY_CONVERT(NVARCHAR(3), industry) AS short_industry FROM {T} ORDER BY event_date, country, industry",
        true,
    ),
    (
        "tsql_datetimeoffsetfromparts",
        "SELECT TOP 5 DATETIMEOFFSETFROMPARTS(2024, 2, 29, 12, 34, 56, 789, 3, 5, 30) AS rebuilt FROM {T} ORDER BY event_date",
        true,
    ),
    (
        "tsql_datename",
        "SELECT TOP 5 DATENAME(month, event_date) AS event_month FROM {T} ORDER BY event_date",
        true,
    ),
    (
        "tsql_datename_week_full_name",
        "SELECT TOP 5 DATENAME(week, event_date) AS event_week, DATENAME(weekday, event_date) AS event_weekday FROM {T} ORDER BY event_date",
        true,
    ),
    (
        "tsql_datepart_weekday_alias",
        "SELECT TOP 5 DATEPART(dw, event_date) AS weekday_number FROM {T} ORDER BY event_date",
        true,
    ),
    (
        "tsql_set_datefirst_default",
        "SET ANSI_NULLS ON; SET QUOTED_IDENTIFIER ON; SET ANSI_WARNINGS ON; SET NOCOUNT ON; SET DATEFIRST 7; SELECT TOP 5 DATEPART(dw, event_date) AS weekday_number FROM {T} ORDER BY event_date",
        true,
    ),
    (
        "tsql_set_datefirst_monday",
        "SET DATEFIRST 1; SELECT TOP 5 DATEPART(dw, event_date) AS weekday_number FROM {T} ORDER BY event_date",
        true,
    ),
    (
        "tsql_set_datefirst_wednesday",
        "SET DATEFIRST 3; SELECT TOP 5 DATEPART(dw, event_date) AS weekday_number FROM {T} ORDER BY event_date",
        true,
    ),
    (
        "tsql_set_datefirst_week_boundary",
        "SET DATEFIRST 1; SELECT TOP 5 DATEPART(week, event_date) AS week_number FROM {T} ORDER BY event_date",
        true,
    ),
    (
        "tsql_datepart_dayofyear_alias",
        "SELECT TOP 5 DATEPART(dy, event_date) AS day_of_year FROM {T} ORDER BY event_date",
        true,
    ),
    (
        "tsql_datepart_iso_week_alias",
        "SELECT TOP 5 DATEPART(iso_week, event_date) AS iso_week_number FROM {T} ORDER BY event_date",
        true,
    ),
    (
        "tsql_datepart_week_quarter_alias",
        "SELECT TOP 5 DATEPART(wk, event_date) AS week_number, DATEPART(qq, event_date) AS quarter_number FROM {T} ORDER BY event_date",
        true,
    ),
    (
        "tsql_datepart_week_full_name",
        "SELECT TOP 5 DATEPART(week, event_date) AS week_number FROM {T} ORDER BY event_date",
        true,
    ),
    (
        "tsql_datepart_subsecond_aliases",
        "SELECT TOP 5 DATEPART(ms, CAST(event_date AS TIMESTAMP)) AS milliseconds, DATEPART(mcs, CAST(event_date AS TIMESTAMP)) AS microseconds, DATEPART(ns, CAST(event_date AS TIMESTAMP)) AS nanoseconds FROM {T} ORDER BY event_date",
        true,
    ),
    (
        "tsql_datepart_tzoffset_fixed_offset",
        "SELECT TOP 5 DATEPART(tzoffset, CAST(event_date AS TIMESTAMP) AT TIME ZONE '+05:30') AS offset_minutes FROM {T} ORDER BY event_date",
        true,
    ),
    (
        "tsql_datename_tzoffset_fixed_offset",
        "SELECT TOP 5 DATENAME(tzoffset, CAST(event_date AS TIMESTAMP) AT TIME ZONE '+05:30') AS offset_text FROM {T} ORDER BY event_date",
        true,
    ),
    (
        "tsql_datename_iso_week_alias",
        "SELECT TOP 5 DATENAME(isowk, event_date) AS iso_week_number FROM {T} ORDER BY event_date",
        true,
    ),
    (
        "tsql_datename_dayofyear_alias",
        "SELECT TOP 5 DATENAME(dy, event_date) AS day_of_year FROM {T} ORDER BY event_date",
        true,
    ),
    (
        "tsql_datename_time_parts",
        "SELECT TOP 5 DATENAME(quarter, event_date) AS quarter_name, DATENAME(hour, CAST(event_date AS TIMESTAMP)) AS hour_name, DATENAME(minute, CAST(event_date AS TIMESTAMP)) AS minute_name, DATENAME(second, CAST(event_date AS TIMESTAMP)) AS second_name FROM {T} ORDER BY event_date",
        true,
    ),
    (
        "tsql_datename_subsecond_parts",
        "SELECT TOP 5 DATENAME(millisecond, CAST(event_date AS TIMESTAMP)) AS millisecond_name, DATENAME(microsecond, CAST(event_date AS TIMESTAMP)) AS microsecond_name, DATENAME(nanosecond, CAST(event_date AS TIMESTAMP)) AS nanosecond_name FROM {T} ORDER BY event_date",
        true,
    ),
    (
        "tsql_dateadd_weekday_alias",
        "SELECT TOP 5 DATEADD(dw, 1, event_date) AS next_day FROM {T} ORDER BY event_date",
        true,
    ),
    (
        "tsql_dateadd_dayofyear_alias",
        "SELECT TOP 5 DATEADD(dy, 1, event_date) AS next_day FROM {T} ORDER BY event_date",
        true,
    ),
    (
        "tsql_dateadd",
        "SELECT TOP 5 DATEADD(dd, 1, event_date) AS next_day FROM {T} ORDER BY event_date",
        true,
    ),
    (
        "tsql_dateadd_microsecond",
        "SELECT TOP 5 DATEADD(microsecond, 250, CAST(event_date AS TIMESTAMP)) AS shifted FROM {T} ORDER BY event_date",
        true,
    ),
    (
        "tsql_datediff",
        "SELECT TOP 5 DATEDIFF(dd, DATE '2026-01-01', event_date) AS days FROM {T} ORDER BY event_date",
        true,
    ),
    (
        "tsql_datediff_big",
        "SELECT TOP 5 DATEDIFF_BIG(dd, DATE '2026-01-01', event_date) AS days FROM {T} ORDER BY event_date",
        true,
    ),
    (
        "tsql_datepart",
        "SELECT TOP 5 DATEPART(yyyy, event_date) AS event_year FROM {T} ORDER BY event_date",
        true,
    ),
    (
        "tsql_convert",
        "SELECT TOP 5 event_date, user_id, CONVERT(BIGINT, actions) AS actions_bigint FROM {T} ORDER BY event_date, user_id, actions",
        true,
    ),
    (
        "tsql_try_convert",
        "SELECT TOP 5 event_date, user_id, TRY_CONVERT(BIGINT, actions) AS actions_bigint FROM {T} ORDER BY event_date, user_id, actions",
        true,
    ),
    (
        "tsql_try_convert_decimal",
        "SELECT TOP 8 user_id, TRY_CONVERT(DECIMAL(10,2), CASE WHEN actions % 2 = 0 THEN CAST(actions AS VARCHAR) ELSE country END) AS actions_decimal FROM {T} ORDER BY event_date, user_id, actions",
        true,
    ),
    (
        "tsql_try_cast_decimal",
        "SELECT TOP 8 user_id, TRY_CAST(CASE WHEN actions % 2 = 0 THEN CAST(actions AS VARCHAR) ELSE country END AS DECIMAL(10,2)) AS actions_decimal FROM {T} ORDER BY event_date, user_id, actions",
        true,
    ),
    (
        "tsql_convert_decimal",
        "SELECT TOP 8 user_id, CONVERT(DECIMAL(10,2), CASE WHEN actions % 2 = 0 THEN CAST(actions AS VARCHAR) ELSE '0' END) AS actions_decimal FROM {T} ORDER BY event_date, user_id, actions",
        true,
    ),
    (
        "tsql_try_parse_decimal",
        "SELECT TOP 8 user_id, TRY_PARSE(CASE WHEN actions % 2 = 0 THEN CAST(actions AS VARCHAR) ELSE country END AS DECIMAL(10,2)) AS actions_decimal FROM {T} ORDER BY event_date, user_id, actions",
        true,
    ),
    (
        "tsql_convert_varchar",
        "SELECT TOP 5 user_id, CONVERT(VARCHAR, actions) AS actions_text FROM {T} ORDER BY event_date, user_id, actions",
        true,
    ),
    (
        "tsql_try_convert_varchar",
        "SELECT TOP 5 user_id, TRY_CONVERT(VARCHAR, actions) AS actions_text FROM {T} ORDER BY event_date, user_id, actions",
        true,
    ),
    (
        "tsql_try_cast_varchar",
        "SELECT TOP 5 user_id, TRY_CAST(actions AS VARCHAR) AS actions_text FROM {T} ORDER BY event_date, user_id, actions",
        true,
    ),
    (
        "tsql_try_convert_nvarchar",
        "SELECT TOP 5 user_id, TRY_CONVERT(NVARCHAR, actions) AS actions_text FROM {T} ORDER BY event_date, user_id, actions",
        true,
    ),
    (
        "tsql_convert_date_literals",
        "SELECT CONVERT(DATE, '12/31/2024', 101) AS us_date, CONVERT(DATE, 'Dec 31 2024', 0) AS named_date, CONVERT(DATE, '20241231', 112) AS compact_date FROM {T} LIMIT 1",
        true,
    ),
    (
        "tsql_convert_timestamp_literals",
        "SELECT CONVERT(DATETIME2, '2024-12-31T23:59:59.123', 126) AS iso_timestamp, TRY_CONVERT(DATETIME2, '12/31/2024', 101) AS us_timestamp FROM {T} LIMIT 1",
        true,
    ),
    (
        "tsql_trim_characters",
        "SELECT user_id, TRIM(BOTH 'x' FROM CONCAT('x', region, 'x')) AS trimmed FROM {T} ORDER BY user_id, region LIMIT 12",
        true,
    ),
    (
        "tsql_bounded_pivot",
        "SELECT * FROM (SELECT region, surface, actions FROM {T}) src PIVOT (SUM(actions) FOR surface IN ([Chat], [Export])) p ORDER BY region",
        true,
    ),
    (
        "tsql_bounded_unpivot",
        "SELECT * FROM (SELECT region, actions, errors FROM {T}) src UNPIVOT (measure FOR metric IN ([actions], [errors])) p ORDER BY region, metric, measure",
        true,
    ),
    (
        "tsql_bounded_cross_apply",
        "SELECT t.user_id, a.next_actions FROM {T} t CROSS APPLY (SELECT 1 AS next_actions) AS a ORDER BY t.user_id LIMIT 10",
        true,
    ),
    (
        "tsql_correlated_cross_apply",
        "SELECT t.user_id, a.next_user_id FROM {T} t CROSS APPLY (VALUES (t.user_id + 1)) AS a(next_user_id) ORDER BY t.user_id LIMIT 10",
        true,
    ),
    (
        "tsql_correlated_outer_apply",
        "SELECT t.user_id, a.next_user_id FROM {T} t OUTER APPLY (VALUES (t.user_id + 1)) AS a(next_user_id) ORDER BY t.user_id LIMIT 10",
        true,
    ),
    (
        "in_list",
        "SELECT country, SUM(actions) AS a FROM {T} WHERE country IN ('Japan', 'Brazil', 'Kenya') GROUP BY country ORDER BY country",
        true,
    ),
    (
        "in_unnest_array",
        "SELECT country, COUNT(*) AS n FROM {T} WHERE country IN UNNEST(ARRAY['Japan', 'Brazil', 'Kenya']) GROUP BY country ORDER BY country",
        true,
    ),
    (
        "equals_any_array",
        "SELECT country, COUNT(*) AS n FROM {T} WHERE country = ANY(ARRAY['Japan', 'Brazil', 'Kenya']) GROUP BY country ORDER BY country",
        true,
    ),
    (
        "not_equals_all_array",
        "SELECT country, COUNT(*) AS n FROM {T} WHERE country <> ALL(ARRAY['Japan', 'Brazil', 'Kenya']) GROUP BY country ORDER BY country",
        true,
    ),
    (
        "array_scalar_functions",
        "SELECT CARDINALITY(ARRAY[1, 2, 3]) AS card, ARRAY_POSITION(ARRAY[1, 2, 3], 2) AS pos, ARRAY_JOIN(ARRAY['a', 'b'], '-') AS joined, ARRAYS_OVERLAP(ARRAY[1, 2], ARRAY[2, 3]) AS overlap, ARRAY_HAS_DUPLICATES(ARRAY[1, 1, 2]) AS has_duplicates, ARRAY_APPEND(ARRAY[1, 2], 3) AS appended, ARRAY_PREPEND(ARRAY[1, 2], 0) AS prepended FROM {T} LIMIT 1",
        false,
    ),
    (
        "regexp_count_and_extract_all",
        "SELECT REGEXP_COUNT('banana', 'ana') AS count, REGEXP_EXTRACT_ALL('id=12 id=34', 'id=([0-9]+)') AS ids FROM {T} LIMIT 1",
        false,
    ),
    (
        "array_remove",
        "SELECT ARRAY_REMOVE(ARRAY[1, 2, 2, 3], 2) AS removed FROM {T} LIMIT 1",
        false,
    ),
    (
        "array_sort_nested_rows",
        "SELECT ARRAY_SORT(ARRAY[ROW(2), ROW(1)]) AS sorted_rows FROM {T} LIMIT 1",
        false,
    ),
    (
        "array_sort_desc_nulls_last",
        "SELECT ARRAY_SORT_DESC(ARRAY[3, NULL, 1, 2]) AS sorted_values FROM {T} LIMIT 1",
        false,
    ),
    (
        "array_sort_comparator",
        "SELECT ARRAY_SORT(ARRAY[3, 1, 2], (x, y) -> CASE WHEN x < y THEN -1 WHEN x > y THEN 1 ELSE 0 END) AS sorted_values FROM {T} LIMIT 1",
        false,
    ),
    (
        "array_sort_comparator_capture",
        "SELECT ARRAY_SORT(ARRAY[3, 1, 2], (x, y) -> CASE WHEN x < y THEN -1 WHEN x > y THEN 1 ELSE actions - actions END) AS sorted_values FROM {T} LIMIT 1",
        false,
    ),
    (
        "array_set_and_extrema_functions",
        "SELECT ARRAY_UNION(ARRAY[1, 2], ARRAY[2, 3]) AS unioned, ARRAY_INTERSECT(ARRAY[1, 2], ARRAY[2, 3]) AS intersected, ARRAY_EXCEPT(ARRAY[1, 2], ARRAY[2, 3]) AS excepted, ARRAY_FIRST(ARRAY[4, 5]) AS first_value, ARRAY_LAST(ARRAY[4, 5]) AS last_value, ARRAY_MIN(ARRAY[4, 5]) AS min_value, ARRAY_MAX(ARRAY[4, 5]) AS max_value FROM {T} LIMIT 1",
        false,
    ),
    (
        "array_narrow_extrema",
        "SELECT ARRAY_MIN(ARRAY[CAST(9 AS INTEGER), CAST(1 AS INTEGER)]) AS min_value, ARRAY_MAX(ARRAY[CAST(9 AS INTEGER), CAST(1 AS INTEGER)]) AS max_value FROM {T} LIMIT 1",
        false,
    ),
    (
        "array_boolean_extrema",
        "SELECT ARRAY_MIN(ARRAY[true, NULL, false]) AS min_value, ARRAY_MAX(ARRAY[true, NULL, false]) AS max_value FROM {T} LIMIT 1",
        false,
    ),
    (
        "array_split_into_chunks",
        "SELECT ARRAY_SPLIT_INTO_CHUNKS(ARRAY[1, 2, 3, 4, 5], 2) AS chunks FROM {T} LIMIT 1",
        true,
    ),
    (
        "array_ngrams",
        "SELECT ARRAY_NGRAMS(ARRAY[1, 2, 3, 4], 2) AS ngrams FROM {T} LIMIT 1",
        true,
    ),
    (
        "array_combinations",
        "SELECT COMBINATIONS(ARRAY[1, 2, 3], 2) AS combinations FROM {T} LIMIT 1",
        true,
    ),
    (
        "array_first_last_predicates",
        "SELECT ARRAY_FIRST(ARRAY[1, 4, 2, 5], x -> x > 2) AS first_match, ARRAY_LAST(ARRAY[1, 4, 2, 5], x -> x > 2) AS last_match FROM {T} LIMIT 1",
        false,
    ),
    (
        "array_vector_metrics",
        "SELECT EUCLIDEAN_DISTANCE(ARRAY[1.0, 2.0], ARRAY[3.0, 4.0]) AS distance, DOT_PRODUCT(ARRAY[1.0, 2.0], ARRAY[3.0, 4.0]) AS dot FROM {T} LIMIT 1",
        false,
    ),
    (
        "array_histogram",
        "SELECT ARRAY_HISTOGRAM(ARRAY[2, 1, NULL, 2]) AS histogram FROM {T} LIMIT 1",
        true,
    ),
    (
        "array_histogram_boolean",
        "SELECT ARRAY_HISTOGRAM(ARRAY[true, false, true]) AS histogram FROM {T} LIMIT 1",
        true,
    ),
    (
        "array_histogram_float",
        "SELECT ARRAY_HISTOGRAM(ARRAY[CAST(2.5 AS DOUBLE), CAST(-0.0 AS DOUBLE), CAST(0.0 AS DOUBLE), CAST('NaN' AS DOUBLE)]) AS histogram FROM {T} LIMIT 1",
        true,
    ),
    (
        "array_histogram_decimal",
        "SELECT ARRAY_HISTOGRAM(ARRAY[DECIMAL '1.25', DECIMAL '1.25', DECIMAL '2.50']) AS histogram FROM {T} LIMIT 1",
        true,
    ),
    (
        "array_histogram_temporal",
        "SELECT ARRAY_HISTOGRAM(ARRAY[CAST('2024-01-01' AS DATE), CAST('2024-01-01' AS DATE), CAST('2024-02-01' AS DATE)]) AS histogram FROM {T} LIMIT 1",
        true,
    ),
    (
        "array_histogram_timestamp",
        "SELECT ARRAY_HISTOGRAM(ARRAY[TIMESTAMP '2024-01-01 00:00:00', TIMESTAMP '2024-01-01 00:00:00', TIMESTAMP '2024-02-01 00:00:00']) AS histogram FROM {T} LIMIT 1",
        true,
    ),
    (
        "array_histogram_timestamp_with_timezone",
        "SELECT ARRAY_HISTOGRAM(ARRAY[TIMESTAMP WITH TIME ZONE '2024-01-01 00:00:00Z', TIMESTAMP WITH TIME ZONE '2024-01-01 00:00:00Z', TIMESTAMP WITH TIME ZONE '2024-02-01 00:00:00Z']) AS histogram FROM {T} LIMIT 1",
        true,
    ),
    (
        "array_membership_and_trim",
        "SELECT CONTAINS(ARRAY[1, 2, 3], 2) AS contains_value, TRIM_ARRAY(ARRAY[1, 2, 3], 1) AS trimmed FROM {T} LIMIT 1",
        false,
    ),
    (
        "array_zip_padding",
        "SELECT CARDINALITY(ZIP(ARRAY[1, 2], ARRAY['a'])) AS zipped_cardinality FROM {T} LIMIT 1",
        false,
    ),
    (
        "array_zip_with_lambda",
        "SELECT ZIP_WITH(ARRAY[1, 2], ARRAY[10], (x, y) -> x + y) AS summed FROM {T} LIMIT 1",
        false,
    ),
    (
        "array_filter_lambda",
        "SELECT FILTER(ARRAY[1, 2, NULL, 3], x -> x > 1) AS filtered FROM {T} LIMIT 1",
        false,
    ),
    (
        "array_match_lambdas",
        "SELECT ALL_MATCH(ARRAY[1, 2, 3], x -> x > 0) AS all_positive, ANY_MATCH(ARRAY[1, NULL, 3], x -> x > 2) AS any_gt_two, NONE_MATCH(ARRAY[1, 2, NULL], x -> x > 3) AS none_gt_three FROM {T} LIMIT 1",
        false,
    ),
    (
        "array_transform_lambda",
        "SELECT TRANSFORM(ARRAY[1, NULL, 3], x -> x + 1) AS transformed FROM {T} LIMIT 1",
        false,
    ),
    (
        "array_reduce_lambda",
        "SELECT REDUCE(ARRAY[1, 2, 3], 0, (state, value) -> state + value, state -> state * 2) AS reduced FROM {T} LIMIT 1",
        false,
    ),
    (
        "map_filter_lambda",
        "SELECT MAP_FILTER(MAP(ARRAY['a', 'b'], ARRAY[1, 2]), (key, value) -> value > 1) AS filtered FROM {T} LIMIT 1",
        false,
    ),
    (
        "transform_values_lambda",
        "SELECT TRANSFORM_VALUES(MAP(ARRAY['a', 'b'], ARRAY[1, 2]), (key, value) -> value + 1) AS transformed FROM {T} LIMIT 1",
        false,
    ),
    (
        "transform_keys_lambda",
        "SELECT TRANSFORM_KEYS(MAP(ARRAY['a', 'b'], ARRAY[1, 2]), (key, value) -> CONCAT(key, '_x')) AS transformed FROM {T} LIMIT 1",
        false,
    ),
    (
        "map_zip_with_lambda",
        "SELECT MAP_ZIP_WITH(MAP(ARRAY['a', 'b'], ARRAY[1, 2]), MAP(ARRAY['b', 'c'], ARRAY[10, 20]), (key, left_value, right_value) -> COALESCE(left_value, 0) + COALESCE(right_value, 0)) AS merged FROM {T} LIMIT 1",
        false,
    ),
    (
        "contains_sequence",
        "SELECT CONTAINS_SEQUENCE(ARRAY[1, NULL, 2], ARRAY[NULL, 2]) AS present, CONTAINS_SEQUENCE(ARRAY[1, 2, 3], ARRAY[3, 2]) AS absent FROM {T} LIMIT 1",
        false,
    ),
    (
        "array_concat_variadic",
        "SELECT ARRAY_CONCAT(ARRAY[1, 2], ARRAY[3], ARRAY[4, 5]) AS values FROM {T} LIMIT 1",
        false,
    ),
    (
        "map_scalar_functions",
        "SELECT MAP_ELEMENT_AT(MAP(ARRAY['a', 'b'], ARRAY[10, 20]), 'b') AS value, ELEMENT_AT(MAP(ARRAY['a', 'b'], ARRAY[10, 20]), 'b') AS element_value, MAP_CONTAINS_KEY(MAP(ARRAY['a', 'b'], ARRAY[10, 20]), 'a') AS has_key, MAP(ARRAY['a', 'b'], ARRAY[10, 20]) = MAP(ARRAY['b', 'a'], ARRAY[20, 10]) AS same FROM {T} LIMIT 1",
        false,
    ),
    (
        "map_narrow_integer_lookup",
        "SELECT MAP_ELEMENT_AT(MAP(ARRAY[CAST(42 AS INTEGER)], ARRAY[7]), CAST(42 AS INTEGER)) AS value FROM {T} LIMIT 1",
        false,
    ),
    (
        "map_concat_and_projection",
        "SELECT MAP_ELEMENT_AT(MAP_CONCAT(MAP(ARRAY['a', 'b'], ARRAY[10, 20]), MAP(ARRAY['b', 'c'], ARRAY[30, 40])), 'b') AS replaced, MAP_KEYS(MAP_CONCAT(MAP(ARRAY['a'], ARRAY[10]), MAP(ARRAY['b'], ARRAY[20]))) AS keys FROM {T} LIMIT 1",
        false,
    ),
    (
        "map_concat_three_way_replacement",
        "SELECT MAP_ELEMENT_AT(MAP_CONCAT(MAP(ARRAY['a', 'b'], ARRAY[10, 20]), MAP(ARRAY['b', 'c'], ARRAY[30, 40]), MAP(ARRAY['c', 'd'], ARRAY[50, 60])), 'c') AS replaced, CARDINALITY(MAP_CONCAT(MAP(ARRAY['a'], ARRAY[10]), MAP(ARRAY['b'], ARRAY[20]), MAP(ARRAY['c'], ARRAY[30]))) AS key_count FROM {T} LIMIT 1",
        false,
    ),
    (
        "map_from_entries_and_projection",
        "SELECT MAP_ELEMENT_AT(MAP_FROM_ENTRIES(ARRAY[ROW('a', 10), ROW('b', 20)]), 'b') AS value, MAP_KEYS(MAP_FROM_ENTRIES(ARRAY[ROW('a', 10), ROW('b', 20)])) AS keys FROM {T} LIMIT 1",
        false,
    ),
    (
        "map_temporal_keys",
        "SELECT ELEMENT_AT(MAP(ARRAY[TIMESTAMP '2024-01-01 00:00:00'], ARRAY[7]), TIMESTAMP '2024-01-01 00:00:00') AS value, MAP_ELEMENT_AT(MAP_CONCAT(MAP(ARRAY[TIMESTAMP '2024-01-01 00:00:00'], ARRAY[1]), MAP(ARRAY[TIMESTAMP '2024-01-01 00:00:00'], ARRAY[2])), TIMESTAMP '2024-01-01 00:00:00') AS replaced FROM {T} LIMIT 1",
        false,
    ),
    (
        "map_timestamp_keys_with_timezone",
        "SELECT MAP_CONTAINS_KEY(MAP(ARRAY[TIMESTAMP WITH TIME ZONE '2024-01-01 00:00:00Z'], ARRAY[7]), TIMESTAMP WITH TIME ZONE '2024-01-01 00:00:00Z') AS has_key, ELEMENT_AT(MAP(ARRAY[TIMESTAMP WITH TIME ZONE '2024-01-01 00:00:00Z'], ARRAY[7]), TIMESTAMP WITH TIME ZONE '2024-01-01 00:00:00Z') AS value FROM {T} LIMIT 1",
        false,
    ),
    (
        "map_nullable_equality",
        "SELECT MAP(ARRAY['a', 'b'], ARRAY[10, NULL]) = MAP(ARRAY['b', 'a'], ARRAY[NULL, 10]) AS same, MAP(ARRAY['a', 'b'], ARRAY[10, NULL]) = MAP(ARRAY['a', 'b'], ARRAY[11, NULL]) AS different FROM {T} LIMIT 1",
        false,
    ),
    (
        "null_safe_complex_equality",
        "SELECT ARRAY[1, NULL] IS NOT DISTINCT FROM ARRAY[1, NULL] AS arrays_same, MAP(ARRAY['a', 'b'], ARRAY[10, NULL]) IS NOT DISTINCT FROM MAP(ARRAY['b', 'a'], ARRAY[NULL, 10]) AS maps_same, ROW(ARRAY[1, NULL]) IS NOT DISTINCT FROM ROW(ARRAY[1, NULL]) AS rows_same, ROW(NULL) IS NOT DISTINCT FROM ROW(NULL) AS null_rows_same FROM {T} LIMIT 1",
        false,
    ),
    (
        "row_lexicographic_ordering",
        "SELECT ROW(1, 2) < ROW(1, 3) AS first_less, ROW(2, 0) > ROW(1, 99) AS later_less, ROW(1, NULL) < ROW(1, 3) AS unknown_field FROM {T} LIMIT 1",
        false,
    ),
    (
        "nested_row_lexicographic_ordering",
        "SELECT ROW(ROW(1, 2), 3) < ROW(ROW(1, 3), 3) AS nested_less, ROW(ROW(2, NULL), 0) > ROW(ROW(1, 99), 0) AS nested_later, ROW(ROW(1, NULL), 3) < ROW(ROW(1, 3), 3) AS nested_unknown FROM {T} LIMIT 1",
        false,
    ),
    (
        "date_array_functions",
        "SELECT CARDINALITY(ARRAY[DATE '2026-01-01', DATE '2026-02-01']) AS card, ARRAY_POSITION(ARRAY[DATE '2026-01-01', DATE '2026-02-01'], DATE '2026-02-01') AS pos, ARRAY_REVERSE(ARRAY[DATE '2026-01-01', DATE '2026-02-01']) AS reversed, ARRAY_DISTINCT(ARRAY[DATE '2026-01-01', DATE '2026-01-01']) AS distinct_dates FROM {T} LIMIT 1",
        false,
    ),
    (
        "date_diff_fixed_units",
        "SELECT DATE_DIFF('DAY', DATE '2026-07-01', event_date) AS days, COUNT(*) AS n FROM {T} GROUP BY DATE_DIFF('DAY', DATE '2026-07-01', event_date) ORDER BY days LIMIT 5",
        true,
    ),
    (
        "date_diff_calendar_units",
        "SELECT DATE_DIFF('MONTH', DATE '2026-01-31', event_date) AS months, COUNT(*) AS n FROM {T} GROUP BY DATE_DIFF('MONTH', DATE '2026-01-31', event_date) ORDER BY months LIMIT 5",
        true,
    ),
    (
        "date_diff_timestamp_and_calendar_units",
        "SELECT DATE_DIFF('NANOSECOND', TIMESTAMP '2026-01-01 00:00:00.000000001', TIMESTAMP '2026-01-01 00:00:00.000000009') AS nanos, DATE_DIFF('MICROSECOND', TIMESTAMP '2026-01-01 00:00:00.000001', TIMESTAMP '2026-01-01 00:00:00.000009') AS micros, DATE_DIFF('MILLISECOND', TIMESTAMP '2026-01-01 00:00:00.001', TIMESTAMP '2026-01-01 00:00:00.009') AS millis, DATE_DIFF('SECOND', TIMESTAMP '2026-01-01 00:00:01', TIMESTAMP '2026-01-01 00:00:09') AS seconds, DATE_DIFF('MINUTE', TIMESTAMP '2026-01-01 00:01:00', TIMESTAMP '2026-01-01 00:09:00') AS minutes, DATE_DIFF('HOUR', TIMESTAMP '2026-01-01 01:00:00', TIMESTAMP '2026-01-01 09:00:00') AS hours, DATE_DIFF('QUARTER', DATE '2026-01-01', DATE '2027-01-01') AS quarters, DATE_DIFF('YEAR', DATE '2026-01-01', DATE '2028-01-01') AS years FROM {T} LIMIT 1",
        false,
    ),
    (
        "date_add_trino_units",
        "SELECT DATE_ADD('week', 2, DATE '2026-01-01') AS plus_weeks, DATE_ADD('quarter', 1, DATE '2026-01-31') AS plus_quarter, DATE_ADD('hour', 3, TIMESTAMP '2026-01-01 00:00:00') AS plus_hours, DATE_ADD('millisecond', 1, TIMESTAMP '2026-01-01 00:00:00') AS plus_millis FROM {T} LIMIT 1",
        false,
    ),
    (
        "date_sub_trino_units",
        "SELECT DATE_SUB('day', 2, DATE '2026-01-01') AS minus_days, DATE_SUB('month', 1, DATE '2026-03-31') AS minus_month FROM {T} LIMIT 1",
        false,
    ),
    (
        "date_trunc_and_format",
        "SELECT DATE_TRUNC('month', TIMESTAMP '2026-02-17 12:34:56.789') AS month_start, DATE_TRUNC('hour', TIMESTAMP '2026-02-17 12:34:56.789') AS hour_start, DATE_FORMAT(TIMESTAMP '2026-02-17 12:34:56.789', '%Y-%m-%d %H:%i:%s') AS formatted FROM {T} LIMIT 1",
        false,
    ),
    (
        "tsql_format_temporal",
        "SELECT FORMAT(TIMESTAMP '2026-02-17 12:34:56.789', 'yyyy-MM-dd HH:mm:ss') AS formatted, FORMAT(DATE '2026-02-17', 'yyyyMMdd') AS compact_date FROM {T} LIMIT 1",
        false,
    ),
    (
        "date_bucket_width_one",
        "SELECT DATE_BUCKET(month, 1, TIMESTAMP '2026-02-17 12:34:56.789') AS month_bucket, DATE_BUCKET(day, 1, TIMESTAMP '2026-02-17 12:34:56.789') AS day_bucket FROM {T} LIMIT 1",
        false,
    ),
    (
        "date_bucket_wider_width",
        "SELECT DATE_BUCKET(month, 3, TIMESTAMP '2026-02-17 12:34:56.789') AS quarter_bucket, DATE_BUCKET(day, 7, TIMESTAMP '2026-02-17 12:34:56.789') AS week_bucket FROM {T} LIMIT 1",
        false,
    ),
    (
        "date_bucket_week_datepart",
        "SELECT DATE_BUCKET(week, 2, event_date) AS fortnight_bucket, COUNT(*) AS n FROM {T} GROUP BY DATE_BUCKET(week, 2, event_date) ORDER BY fortnight_bucket",
        false,
    ),
    (
        "date_bucket_custom_origin",
        "SELECT DATE_BUCKET(month, 1, TIMESTAMP '2026-02-17 12:34:56.789', TIMESTAMP '2020-02-15 00:00:00') AS timestamp_bucket, DATE_BUCKET(month, 3, DATE '2026-02-17', DATE '2020-01-01') AS date_bucket FROM {T} LIMIT 1",
        false,
    ),
    (
        "tsql_runtime_date_style",
        "SELECT TRY_CONVERT(DATE, value, 0) AS named_date, TRY_CONVERT(DATE, value, 1) AS us_short_date, TRY_CONVERT(DATE, value, 101) AS us_date, TRY_CONVERT(DATE, value, 103) AS eu_date, TRY_CONVERT(DATE, value, 23) AS iso_dashed_date, TRY_CONVERT(DATE, value, 112) AS iso_date, TRY_CONVERT(DATE, value, 20) AS odbc_short_date, TRY_CONVERT(DATE, value, 21) AS odbc_millis_short_date, TRY_CONVERT(DATE, value, 120) AS odbc_date, TRY_CONVERT(DATE, value, 121) AS odbc_millis_date, TRY_CONVERT(DATE, value, 126) AS iso_datetime_date, TRY_CONVERT(DATE, value, 102) AS iso_dotted_date, TRY_CONVERT(DATE, value, 104) AS eu_dotted_date, TRY_CONVERT(DATE, value, 105) AS eu_dash_date, TRY_CONVERT(DATE, value, 110) AS us_dash_date, TRY_CONVERT(DATE, value, 111) AS iso_slash_date, TRY_CONVERT(DATE, value, 106) AS eu_text_date, TRY_CONVERT(DATE, value, 107) AS us_text_date FROM (VALUES ('Dec 31 2024'), ('12/31/2024'), ('31/12/2024'), ('2024-12-30'), ('20241230'), ('2024-12-30 12:00:00'), ('2024-12-30 12:00:00.123'), ('2024-12-31T12:00:00.123'), ('2024.12.30'), ('30.12.2024'), ('30-12-2024'), ('12-30-2024'), ('2024/12/30'), ('30 Dec 2024'), ('Dec 30, 2024'), ('bad'), (NULL)) AS values_table(value)",
        false,
    ),
    (
        "width_bucket_and_finiteness",
        "SELECT WIDTH_BUCKET(CAST(2.5 AS DOUBLE), 0, 10, 10) AS bucket, IS_FINITE(CAST(2.5 AS DOUBLE)) AS finite, IS_INFINITE(CAST('Infinity' AS DOUBLE)) AS infinite, IS_NAN(CAST('NaN' AS DOUBLE)) AS nan FROM {T} LIMIT 1",
        false,
    ),
    (
        "string_scalar_compatibility",
        "SELECT CONCAT_WS('-', 'kaveon', 'trino') AS joined, REGEXP_LIKE('Kaveon engine', 'engine') AS matched, REGEXP_EXTRACT('run-42', '([0-9]+)', 1) AS extracted, TRY_CAST('not-a-number' AS INTEGER) AS invalid_cast FROM {T} LIMIT 1",
        false,
    ),
    (
        "regexp_split_distributed",
        "SELECT REGEXP_SPLIT('alpha::beta::', '::') AS parts FROM {T} LIMIT 1",
        false,
    ),
    (
        "contains_large_utf8_compatibility",
        "SELECT CONTAINS('Kaveon engine', 'engine') AS matched FROM {T} LIMIT 1",
        false,
    ),
    (
        "replace_large_utf8_compatibility",
        "SELECT REPLACE('Kaveon engine', 'engine', 'lake') AS replaced FROM {T} LIMIT 1",
        false,
    ),
    (
        "trigonometric_scalar_compatibility",
        "SELECT SIN(PI() / 2) AS sine, COS(0) AS cosine, TAN(0) AS tangent, ATAN2(1, 1) AS atan2_value, DEGREES(PI()) AS degrees, RADIANS(180) AS radians, CBRT(27) AS cube_root, COSH(0) AS hyper_cosine, SINH(0) AS hyper_sine, TANH(0) AS hyper_tangent, E() AS euler, IS_INFINITE(INFINITY()) AS infinity, IS_NAN(NAN()) AS nan, FROM_BASE('ff', 16) AS from_base, TO_BASE(255, 16) AS to_base, ARRAY_SUM(ARRAY[1, 2, 3]) AS array_sum, ARRAY_AVERAGE(ARRAY[1, 2, 3]) AS array_average, ARRAY_SUM(ARRAY[CAST(1.25 AS DECIMAL(10, 2)), CAST(2.30 AS DECIMAL(10, 2))]) AS decimal_sum, ARRAY_AVERAGE(ARRAY[CAST(1.25 AS DECIMAL(10, 2)), CAST(2.30 AS DECIMAL(10, 2))]) AS decimal_average, ARRAY_CUM_SUM(ARRAY[1, 2, 3]) AS array_cum_sum, ARRAY_CUM_SUM(ARRAY[CAST(1.25 AS DECIMAL(10, 2)), CAST(2.30 AS DECIMAL(10, 2))]) AS decimal_cum_sum, BITWISE_AND(12, 10) AS bitwise_and, BITWISE_OR(12, 10) AS bitwise_or, BITWISE_XOR(12, 10) AS bitwise_xor, BITWISE_NOT(12) AS bitwise_not, SIN(NULL) AS null_sine FROM {T} LIMIT 1",
        false,
    ),
    (
        "logarithm_scalar_compatibility",
        "SELECT LOG(EXP(1)) AS natural_log, LOG(10, 100) AS base_log, LOG10(100) AS decimal_log, LOG2(8) AS binary_log FROM {T} LIMIT 1",
        false,
    ),
    (
        "mod_scalar_compatibility",
        "SELECT MOD(17, 5) AS integer_mod, MOD(CAST(7.5 AS DOUBLE), 2) AS float_mod, MOD(NULL, 2) AS null_mod FROM {T} LIMIT 1",
        false,
    ),
    (
        "truncate_scalar_compatibility",
        "SELECT TRUNCATE(CAST(12.987 AS DOUBLE)) AS whole, TRUNCATE(CAST(-12.987 AS DOUBLE), 2) AS scaled, TRUNC(CAST(12.345 AS DOUBLE), 1) AS alias FROM {T} LIMIT 1",
        false,
    ),
    (
        "timestamp_decimal_array_functions",
        "SELECT CARDINALITY(ARRAY[CAST('2026-01-01 00:00:00.000000' AS TIMESTAMP), CAST('2026-02-01 00:00:00.000000' AS TIMESTAMP)]) AS timestamp_card, ARRAY_POSITION(ARRAY[CAST('2026-01-01 00:00:00.000000' AS TIMESTAMP), CAST('2026-02-01 00:00:00.000000' AS TIMESTAMP)], CAST('2026-02-01 00:00:00.000000' AS TIMESTAMP)) AS timestamp_pos, CARDINALITY(ARRAY[CAST(1.20 AS DECIMAL(10, 2)), CAST(2.30 AS DECIMAL(10, 2))]) AS decimal_card, ARRAY_POSITION(ARRAY[CAST(1.20 AS DECIMAL(10, 2)), CAST(2.30 AS DECIMAL(10, 2))], CAST(2.30 AS DECIMAL(10, 2))) AS decimal_pos FROM {T} LIMIT 1",
        false,
    ),
    (
        "real_array_position",
        "SELECT ARRAY_POSITION(ARRAY[CAST(1.0000001 AS REAL), CAST(1.0000002 AS REAL)], CAST(1.0000002 AS REAL)) AS real_pos FROM {T} LIMIT 1",
        false,
    ),
    (
        "integer_array_position",
        "SELECT ARRAY_POSITION(ARRAY[CAST(7 AS INTEGER), CAST(11 AS INTEGER)], CAST(11 AS INTEGER)) AS integer_pos FROM {T} LIMIT 1",
        false,
    ),
    (
        "int8_array_position",
        "SELECT ARRAY_POSITION(ARRAY[CAST(-7 AS TINYINT), CAST(-128 AS TINYINT)], CAST(-128 AS TINYINT)) AS int8_pos FROM {T} LIMIT 1",
        false,
    ),
    (
        "int16_array_position",
        "SELECT ARRAY_POSITION(ARRAY[CAST(-300 AS SMALLINT), CAST(-32768 AS SMALLINT)], CAST(-32768 AS SMALLINT)) AS int16_pos FROM {T} LIMIT 1",
        false,
    ),
    (
        "uint32_array_position",
        "SELECT ARRAY_POSITION(ARRAY[CAST(7 AS UINT32), CAST(4294967295 AS UINT32)], CAST(4294967295 AS UINT32)) AS uint32_pos FROM {T} LIMIT 1",
        false,
    ),
    (
        "uint16_array_position",
        "SELECT ARRAY_POSITION(ARRAY[CAST(7 AS UINT16), CAST(65535 AS UINT16)], CAST(65535 AS UINT16)) AS uint16_pos FROM {T} LIMIT 1",
        false,
    ),
    (
        "uint64_array_position",
        "SELECT ARRAY_POSITION(ARRAY[CAST(7 AS UINT64), CAST(18446744073709551615 AS UINT64)], CAST(18446744073709551615 AS UINT64)) AS uint64_pos FROM {T} LIMIT 1",
        false,
    ),
    (
        "uint8_array_position",
        "SELECT ARRAY_POSITION(ARRAY[CAST(7 AS UINT8), CAST(255 AS UINT8)], CAST(255 AS UINT8)) AS uint8_pos FROM {T} LIMIT 1",
        false,
    ),
    (
        "complex_value_projection",
        "SELECT ARRAY[1, 2, NULL] AS values, MAP(ARRAY['a', 'b'], ARRAY[10, 20]) AS labels FROM {T} LIMIT 1",
        false,
    ),
    (
        "nested_complex_value_projection",
        "SELECT ROW(1, 'alpha') AS record, MAP_KEYS(MAP(ARRAY['a', 'b'], ARRAY[10, 20])) AS keys FROM {T} LIMIT 1",
        false,
    ),
    (
        "json_parse_and_format",
        "SELECT JSON_FORMAT(JSON_PARSE('{\"x\":7}')) AS formatted FROM {T} LIMIT 1",
        false,
    ),
    (
        "json_array_constructor",
        "SELECT JSON_ARRAY(7, 'x', NULL) AS constructed FROM {T} LIMIT 1",
        false,
    ),
    (
        "json_array_absent_on_null",
        "SELECT JSON_ARRAY(7, NULL, 'x' ABSENT ON NULL) AS constructed FROM {T} LIMIT 1",
        false,
    ),
    (
        "json_array_null_on_null",
        "SELECT JSON_ARRAY(7, NULL, 'x' NULL ON NULL) AS constructed FROM {T} LIMIT 1",
        false,
    ),
    (
        "json_object_constructor",
        "SELECT JSON_OBJECT('answer', 7, 'label', 'x') AS constructed FROM {T} LIMIT 1",
        false,
    ),
    (
        "json_object_sql_standard_constructor",
        "SELECT JSON_OBJECT('answer' : 7, 'omitted' : NULL ABSENT ON NULL) AS constructed FROM {T} LIMIT 1",
        false,
    ),
    (
        "json_object_value_constructor",
        "SELECT JSON_OBJECT('answer' VALUE 7, 'label' VALUE 'x') AS constructed FROM {T} LIMIT 1",
        false,
    ),
    (
        "json_object_with_unique_keys",
        "SELECT JSON_OBJECT('answer' : 7, 'label' VALUE 'x' WITH UNIQUE KEYS) AS constructed FROM {T} LIMIT 1",
        false,
    ),
    (
        "json_object_null_on_null",
        "SELECT JSON_OBJECT('answer' : NULL, 'label' : 'x' NULL ON NULL) AS constructed FROM {T} LIMIT 1",
        false,
    ),
    (
        "json_scalar_path",
        "SELECT JSON_VALUE(JSON_PARSE('{\"x\":7}'), '$.x') AS value FROM {T} LIMIT 1",
        false,
    ),
    (
        "json_scalar_path_returning_bigint",
        "SELECT JSON_VALUE(JSON_PARSE('{\"x\":7}'), '$.x' RETURNING BIGINT) AS value FROM {T} LIMIT 1",
        false,
    ),
    (
        "json_scalar_path_returning_decimal",
        "SELECT JSON_VALUE(JSON_PARSE('{\"amount\":12.34}'), '$.amount' RETURNING DECIMAL(10, 2)) AS value FROM {T} LIMIT 1",
        false,
    ),
    (
        "json_scalar_path_returning_narrow_integers",
        "SELECT JSON_VALUE(JSON_PARSE('{\"tiny\":7,\"small\":300}'), '$.tiny' RETURNING TINYINT) AS tiny_value, JSON_VALUE(JSON_PARSE('{\"tiny\":7,\"small\":300}'), '$.small' RETURNING SMALLINT) AS small_value FROM {T} LIMIT 1",
        false,
    ),
    (
        "json_scalar_path_returning_boolean",
        "SELECT JSON_VALUE(JSON_PARSE('{\"enabled\":true}'), '$.enabled' RETURNING BOOLEAN) AS enabled FROM {T} LIMIT 1",
        false,
    ),
    (
        "json_scalar_path_returning_varchar",
        "SELECT JSON_VALUE(JSON_PARSE('{\"label\":\"ready\"}'), '$.label' RETURNING VARCHAR) AS label FROM {T} LIMIT 1",
        false,
    ),
    (
        "json_query_path_returning_varchar",
        "SELECT JSON_QUERY(JSON_PARSE('{\"items\":[1,2]}'), '$.items' RETURNING VARCHAR) AS items FROM {T} LIMIT 1",
        false,
    ),
    (
        "json_exists_path",
        "SELECT JSON_EXISTS(JSON_PARSE('{\"x\":7}'), '$.x') AS present, JSON_EXISTS(JSON_PARSE('{\"x\":7}'), '$.missing') AS absent FROM {T} LIMIT 1",
        false,
    ),
    (
        "json_query_path",
        "SELECT JSON_QUERY(JSON_PARSE('{\"x\":{\"y\":7}}'), '$.x') AS object_value FROM {T} LIMIT 1",
        false,
    ),
    (
        "json_query_path_returning_json",
        "SELECT JSON_QUERY(JSON_PARSE('{\"x\":{\"y\":7}}'), '$.x' RETURNING JSON) AS object_value FROM {T} LIMIT 1",
        false,
    ),
    (
        "json_query_array_wildcard",
        "SELECT JSON_QUERY(JSON_PARSE('{\"items\":[{\"id\":1},{\"id\":2}]}'), '$.items[*].id') AS ids FROM {T} LIMIT 1",
        false,
    ),
    (
        "json_query_array_range",
        "SELECT JSON_QUERY(JSON_PARSE('{\"items\":[{\"id\":1},{\"id\":2},{\"id\":3}]}'), '$.items[1 to 2].id') AS ids FROM {T} LIMIT 1",
        false,
    ),
    (
        "json_quoted_dot_member",
        "SELECT JSON_VALUE(JSON_PARSE('{\"a.b\":{\"value\":9}}'), '$.\"a.b\".value') AS value FROM {T} LIMIT 1",
        false,
    ),
    (
        "json_array_length",
        "SELECT JSON_ARRAY_LENGTH(JSON_PARSE('[1, 2, 3]')) AS length FROM {T} LIMIT 1",
        false,
    ),
    (
        "json_array_contains_decimal_and_null",
        "SELECT JSON_ARRAY_CONTAINS(JSON_PARSE('[1.25, 2.50, null]'), CAST(2.50 AS DECIMAL(10, 2))) AS decimal_present, JSON_ARRAY_CONTAINS(JSON_PARSE('[1, null, 3]'), NULL) AS null_needle FROM {T} LIMIT 1",
        false,
    ),
    (
        "json_size_container_scalar_null",
        "SELECT JSON_SIZE(JSON_PARSE('{\"items\":[1,2],\"name\":\"x\"}'), '$.items') AS array_size, JSON_SIZE(JSON_PARSE('{\"items\":1}'), '$.items') AS scalar_size, JSON_SIZE(JSON_PARSE('{\"items\":null}'), '$.items') AS null_size FROM {T} LIMIT 1",
        false,
    ),
    (
        "array_has_duplicates_text_and_unique",
        "SELECT ARRAY_HAS_DUPLICATES(ARRAY['alpha', 'beta', 'alpha']) AS text_duplicate, ARRAY_HAS_DUPLICATES(ARRAY[1, 2, 3]) AS unique_values FROM {T} LIMIT 1",
        false,
    ),
    (
        "array_distinct_nested_arrays",
        "SELECT ARRAY_DISTINCT(ARRAY[ARRAY[1, 2], ARRAY[1, 2], ARRAY[2, 1]]) AS distinct_arrays FROM {T} LIMIT 1",
        false,
    ),
    (
        "array_comparison",
        "SELECT ARRAY[1, 2] = ARRAY[1, 2] AS same, ARRAY[1, 2] <> ARRAY[1, 3] AS different FROM {T} LIMIT 1",
        false,
    ),
    (
        "array_nullable_comparison",
        "SELECT ARRAY[1, NULL] = ARRAY[1, NULL] AS same_unknown, ARRAY[1, NULL] = ARRAY[2, NULL] AS different FROM {T} LIMIT 1",
        false,
    ),
    (
        "array_ordering",
        "SELECT ARRAY[1, 2] < ARRAY[1, 3] AS less, ARRAY[1] < ARRAY[1, 2] AS prefix_less FROM {T} LIMIT 1",
        false,
    ),
    (
        "arrays_overlap",
        "SELECT ARRAYS_OVERLAP(ARRAY[1, 2], ARRAY[2, 3]) AS overlaps, ARRAYS_OVERLAP(ARRAY[1], ARRAY[2]) AS disjoint FROM {T} LIMIT 1",
        false,
    ),
    (
        "arrays_overlap_narrow_numeric",
        "SELECT ARRAYS_OVERLAP(ARRAY[CAST(1 AS INTEGER), CAST(3 AS INTEGER)], ARRAY[CAST(2 AS INTEGER), CAST(3 AS INTEGER)]) AS int_overlap, ARRAYS_OVERLAP(ARRAY[CAST(1.5 AS REAL)], ARRAY[CAST(2.5 AS REAL)]) AS float_overlap FROM {T} LIMIT 1",
        false,
    ),
    (
        "arrays_overlap_decimal",
        "SELECT ARRAYS_OVERLAP(ARRAY[CAST(1.25 AS DECIMAL(10, 2))], ARRAY[CAST(1.25 AS DECIMAL(10, 2))]) AS decimal_overlap FROM {T} LIMIT 1",
        false,
    ),
    (
        "scalar_aggregate_filter",
        "SELECT country, COUNT(*) AS n FROM {T} WHERE user_id < (SELECT MAX(user_id) FROM {U}) GROUP BY country ORDER BY country",
        true,
    ),
    (
        "correlated_scalar_aggregate_filter",
        "SELECT t.country, COUNT(*) AS n FROM {T} t WHERE t.actions >= (SELECT MIN(o.actions) FROM {T} o WHERE o.user_id = t.user_id AND o.event_date = t.event_date) GROUP BY t.country ORDER BY country",
        true,
    ),
    (
        "correlated_scalar_count_filter",
        "SELECT t.country, COUNT(*) AS n FROM {T} t WHERE (SELECT COUNT(*) FROM {T} o WHERE o.user_id = t.user_id) > 0 GROUP BY t.country ORDER BY country",
        true,
    ),
    (
        "correlated_exists_positive_limit",
        "SELECT t.country, COUNT(*) AS n FROM {T} t WHERE EXISTS (SELECT * FROM {T} o WHERE o.user_id = t.user_id AND o.actions > 5 LIMIT 1) GROUP BY t.country ORDER BY country",
        true,
    ),
    (
        "correlated_exists_zero_limit",
        "SELECT COUNT(*) AS n FROM {T} t WHERE EXISTS (SELECT * FROM {T} o WHERE o.user_id = t.user_id LIMIT 0)",
        false,
    ),
    (
        "correlated_exists_zero_offset",
        "SELECT t.country, COUNT(*) AS n FROM {T} t WHERE EXISTS (SELECT * FROM {T} o WHERE o.user_id = t.user_id OFFSET 0) GROUP BY t.country ORDER BY country",
        true,
    ),
    (
        "correlated_exists_positive_offset",
        "SELECT COUNT(*) AS n FROM {T} t WHERE EXISTS (SELECT * FROM {T} o WHERE o.user_id = t.user_id OFFSET 1)",
        true,
    ),
    (
        "correlated_not_exists_positive_offset",
        "SELECT COUNT(*) AS n FROM {T} t WHERE NOT EXISTS (SELECT * FROM {T} o WHERE o.user_id = t.user_id OFFSET 1)",
        true,
    ),
    (
        "correlated_exists_positive_offset_composite_key",
        "SELECT COUNT(*) AS n FROM {T} t WHERE EXISTS (SELECT * FROM {T} o WHERE o.user_id = t.user_id AND o.actions = t.actions OFFSET 1)",
        true,
    ),
    (
        "filtered_aggregates",
        "SELECT region, COUNT(*) FILTER (WHERE sessions > 0) AS active_n, SUM(actions) FILTER (WHERE actions > 0) AS positive_actions FROM {T} GROUP BY region ORDER BY region",
        true,
    ),
    (
        "filtered_aggregate_null_distinct_and_extrema",
        "SELECT region, COUNT(*) FILTER (WHERE industry IS NULL) AS null_industry, COUNT(DISTINCT country) FILTER (WHERE actions > 20) AS active_countries, AVG(CAST(actions AS DOUBLE)) FILTER (WHERE actions > 20) AS active_avg, MIN(actions) FILTER (WHERE actions > 20) AS active_min, MAX(actions) FILTER (WHERE actions > 20) AS active_max FROM {T} GROUP BY region ORDER BY region",
        true,
    ),
    (
        "window_filtered_aggregate",
        "SELECT user_id, SUM(actions) FILTER (WHERE actions > 5) OVER (PARTITION BY region) AS active_actions FROM {T} ORDER BY user_id, active_actions LIMIT 20",
        true,
    ),
    (
        "window_distinct_aggregate",
        "SELECT user_id, COUNT(DISTINCT country) OVER (PARTITION BY region) AS countries FROM {T} ORDER BY user_id, countries LIMIT 20",
        true,
    ),
    (
        "not_equal",
        "SELECT COUNT(*) AS n FROM {T} WHERE region <> 'Asia'",
        false,
    ),
    (
        "is_distinct_from_nullable",
        "SELECT COUNT(*) AS n FROM {T} WHERE industry IS DISTINCT FROM 'Retail'",
        false,
    ),
    (
        "is_not_distinct_from_nullable",
        "SELECT COUNT(*) AS n FROM {T} WHERE industry IS NOT DISTINCT FROM 'Retail'",
        false,
    ),
    (
        "try_cast_invalid_to_null",
        "SELECT COUNT(*) AS n FROM {T} WHERE TRY_CAST(country AS BIGINT) IS NULL",
        false,
    ),
    (
        "try_cast_numeric_aggregate",
        "SELECT SUM(TRY_CAST(actions AS BIGINT)) AS total FROM {T}",
        false,
    ),
    (
        "like_prefix",
        "SELECT COUNT(*) AS n FROM {T} WHERE country LIKE 'United%'",
        false,
    ),
    // Late materialisation's shape: every column of the few rows a
    // contains-LIKE admits, then a top-N — the reader decodes the wide
    // rest only for the survivors, and the executor's filter is still the
    // truth on what arrives (the decoder admits short skip runs whole).
    (
        "wide_like_topn",
        "SELECT * FROM {T} WHERE country LIKE '%ted King%' AND actions > 30 ORDER BY event_date DESC, user_id, latency_p75_ms, duration_sec LIMIT 10",
        true,
    ),
    (
        "not_like_ilike",
        "SELECT country, surface, COUNT(*) AS n FROM {T} WHERE country NOT LIKE '%a%' AND surface ILIKE 'sql%' GROUP BY country, surface ORDER BY country, surface",
        true,
    ),
    (
        "like_or_null",
        "SELECT COUNT(*) AS n FROM {T} WHERE industry LIKE 'Gov%' OR industry IS NULL",
        false,
    ),
    (
        "or_predicate",
        "SELECT COUNT(*) AS n FROM {T} WHERE region = 'Africa' OR platform = 'Mobile'",
        false,
    ),
    (
        "null_safe",
        "SELECT COUNT(*) AS n FROM {T} WHERE country IS NOT NULL AND industry IS NULL",
        false,
    ),
    (
        "case_expr",
        "SELECT CASE WHEN region = 'Europe' THEN 'EU' ELSE 'Other' END AS zone, SUM(sessions) AS s FROM {T} GROUP BY CASE WHEN region = 'Europe' THEN 'EU' ELSE 'Other' END ORDER BY zone",
        true,
    ),
    (
        "upper_fn",
        "SELECT UPPER(surface) AS s, COUNT(*) AS n FROM {T} WHERE event_date = '2026-07-04' GROUP BY UPPER(surface) ORDER BY s",
        true,
    ),
    (
        "avg_min_max",
        "SELECT platform, AVG(duration_sec) AS d, MIN(latency_p75_ms) AS lo, MAX(latency_p75_ms) AS hi FROM {T} GROUP BY platform ORDER BY platform",
        true,
    ),
    (
        "text_min_max_grouped",
        "SELECT surface, MIN(country) AS first_country, MAX(event_date) AS last_day FROM {T} GROUP BY surface ORDER BY surface",
        true,
    ),
    (
        "three_keys",
        "SELECT region, platform, license, SUM(actions) AS a FROM {T} GROUP BY region, platform, license ORDER BY a DESC, region, platform, license LIMIT 12",
        true,
    ),
    (
        "mixed_key_types",
        "SELECT country, user_id % 7 AS bucket, COUNT(*) AS n FROM {T} WHERE event_date = '2026-07-15' AND surface = 'Chat' GROUP BY country, user_id % 7 ORDER BY n DESC, country, bucket LIMIT 10",
        true,
    ),
    (
        "having",
        "SELECT industry, SUM(errors) AS e FROM {T} GROUP BY industry HAVING SUM(errors) > 0 ORDER BY e DESC, industry LIMIT 5",
        true,
    ),
    (
        "count_distinct_lowcard",
        "SELECT COUNT(DISTINCT country) AS c, COUNT(DISTINCT surface) AS s FROM {T}",
        false,
    ),
    (
        "count_distinct_grouped_lowcard",
        "SELECT region, COUNT(DISTINCT country) AS c FROM {T} GROUP BY region ORDER BY region",
        true,
    ),
    (
        "count_distinct_grouped_multiple",
        "SELECT region, COUNT(DISTINCT country) AS countries, COUNT(DISTINCT surface) AS surfaces FROM {T} GROUP BY region ORDER BY region",
        true,
    ),
    (
        "date_range_and_dim",
        "SELECT country, SUM(queries_run) AS q FROM {T} WHERE event_date BETWEEN '2026-07-10' AND '2026-07-12' AND platform = 'Web' GROUP BY country ORDER BY q DESC, country LIMIT 5",
        true,
    ),
    (
        "join_users",
        "SELECT u.locale, SUM(t.actions) AS a FROM {T} t JOIN {U} u ON u.user_id = t.user_id WHERE t.event_date = '2026-07-04' AND t.surface = 'API' GROUP BY u.locale ORDER BY a DESC, u.locale LIMIT 5",
        true,
    ),
    (
        "join_dict_keys",
        "SELECT t.country, u.country AS user_country, COUNT(*) AS n FROM {T} t JOIN {U} u ON u.user_id = t.user_id WHERE t.event_date = '2026-07-04' AND t.surface = 'API' AND t.country <> u.country GROUP BY t.country, u.country ORDER BY n DESC, t.country, u.country LIMIT 3",
        true,
    ),
    (
        "join_three_way_reorder",
        "SELECT t.country, COUNT(*) AS n FROM {T} t JOIN {U} u ON u.user_id = t.user_id JOIN {U} v ON v.locale = u.locale WHERE t.event_date = '2026-07-04' GROUP BY t.country ORDER BY n DESC, t.country LIMIT 5",
        true,
    ),
    (
        "join_four_way_reorder",
        "SELECT t.country, COUNT(*) AS n FROM {T} t JOIN {U} u ON u.user_id = t.user_id JOIN {U} v ON v.locale = u.locale JOIN {U} w ON w.user_id = v.user_id WHERE t.event_date = '2026-07-04' GROUP BY t.country ORDER BY n DESC, t.country LIMIT 5",
        true,
    ),
    (
        "join_five_way_reorder",
        "SELECT t.country, COUNT(*) AS n FROM {T} t JOIN {U} u ON u.user_id = t.user_id JOIN {U} v ON v.locale = u.locale JOIN {U} w ON w.user_id = v.user_id JOIN {U} x ON x.locale = w.locale WHERE t.event_date = '2026-07-04' GROUP BY t.country ORDER BY n DESC, t.country LIMIT 5",
        true,
    ),
    (
        "topn_by_key",
        "SELECT country, surface, SUM(actions) AS a FROM {T} WHERE event_date = '2026-07-31' GROUP BY country, surface ORDER BY country, surface LIMIT 8",
        true,
    ),
    (
        "skewed_grouped_aggregate",
        "SELECT CASE WHEN actions % 10 = 0 THEN 'rare' ELSE 'common' END AS bucket, COUNT(*) AS n, SUM(actions) AS total FROM {T} GROUP BY CASE WHEN actions % 10 = 0 THEN 'rare' ELSE 'common' END ORDER BY bucket",
        true,
    ),
    (
        "offset",
        "SELECT country, SUM(actions) AS a FROM {T} GROUP BY country ORDER BY a DESC, country LIMIT 5 OFFSET 5",
        true,
    ),
    (
        "fetch_first",
        "SELECT country, SUM(actions) AS a FROM {T} GROUP BY country ORDER BY a DESC, country FETCH FIRST 5 ROWS ONLY",
        true,
    ),
    (
        "fetch_percent",
        "SELECT country, SUM(actions) AS a FROM {T} GROUP BY country ORDER BY a DESC, country FETCH FIRST 50 PERCENT ROWS ONLY",
        true,
    ),
    (
        "offset_fetch",
        "SELECT country, SUM(actions) AS a FROM {T} GROUP BY country ORDER BY a DESC, country OFFSET 2 ROWS FETCH NEXT 3 ROWS ONLY",
        true,
    ),
    (
        "limit_no_order",
        "SELECT COUNT(*) AS n FROM (SELECT country FROM {T} WHERE event_date = '2026-07-04' LIMIT 100) x",
        false,
    ),
    (
        "union_all",
        "SELECT 'a' AS k, COUNT(*) AS n FROM {T} WHERE region = 'Asia' UNION ALL SELECT 'e', COUNT(*) FROM {T} WHERE region = 'Europe' ORDER BY k",
        true,
    ),
    (
        "union_distinct_projected_key",
        "SELECT country FROM {T} UNION SELECT country FROM {T} ORDER BY country",
        true,
    ),
    (
        "intersect_distinct",
        "SELECT country FROM {T} WHERE region = 'Asia' INTERSECT SELECT country FROM {U} WHERE locale = 'ja-JP' ORDER BY country",
        true,
    ),
    (
        "except_distinct",
        "SELECT country FROM {T} WHERE region = 'Asia' EXCEPT SELECT country FROM {U} WHERE user_id < 0 ORDER BY country",
        true,
    ),
    (
        "intersect_all",
        "SELECT region FROM {T} WHERE user_id < 3 INTERSECT ALL SELECT region FROM {T} WHERE user_id < 5 ORDER BY region",
        true,
    ),
    (
        "except_all",
        "SELECT region FROM {T} WHERE user_id < 5 EXCEPT ALL SELECT region FROM {T} WHERE user_id < 3 ORDER BY region",
        true,
    ),
    (
        "date_set_operation",
        "SELECT value FROM (VALUES (DATE '2026-01-01'), (DATE '2026-01-02')) AS left_values(value) INTERSECT SELECT value FROM (VALUES (DATE '2026-01-02'), (DATE '2026-01-03')) AS right_values(value) ORDER BY value",
        true,
    ),
    (
        "decimal_set_operation",
        "SELECT value FROM (VALUES (CAST(1.20 AS DECIMAL(10, 2))), (CAST(2.30 AS DECIMAL(10, 2)))) AS left_values(value) EXCEPT SELECT value FROM (VALUES (CAST(2.30 AS DECIMAL(10, 2)))) AS right_values(value) ORDER BY value",
        true,
    ),
    (
        "array_set_operation",
        "SELECT value FROM (VALUES (ARRAY[1, 2]), (ARRAY[3])) AS left_values(value) INTERSECT SELECT value FROM (VALUES (ARRAY[3]), (ARRAY[4])) AS right_values(value)",
        false,
    ),
    (
        "map_set_operation",
        "SELECT value FROM (VALUES (MAP(ARRAY['a', 'b'], ARRAY[1, 2]))) AS left_values(value) INTERSECT SELECT value FROM (VALUES (MAP(ARRAY['b', 'a'], ARRAY[2, 1]))) AS right_values(value)",
        false,
    ),
    (
        "map_cardinality",
        "SELECT CARDINALITY(MAP(ARRAY['a', 'b'], ARRAY[1, 2])) AS map_size",
        true,
    ),
    (
        "direct_map_unnest",
        "SELECT key, value FROM UNNEST(MAP(ARRAY['a', 'b'], ARRAY[1, 2])) AS entries(key, value) ORDER BY key",
        true,
    ),
    (
        "correlated_map_unnest",
        "SELECT x.id, entries.key, entries.value FROM (VALUES (1), (2)) AS x(id) CROSS JOIN LATERAL UNNEST(MAP(ARRAY['id'], ARRAY[x.id])) AS entries(key, value) ORDER BY x.id",
        true,
    ),
    (
        "correlated_map_array_unnest_with_ordinality",
        "SELECT x.id, entries.key, entries.value, entries.extra, entries.ord FROM (VALUES (1), (2)) AS x(id) CROSS JOIN LATERAL UNNEST(MAP(ARRAY['id'], ARRAY[x.id]), ARRAY[x.id, x.id + 10]) WITH ORDINALITY AS entries(key, value, extra, ord) ORDER BY x.id, entries.ord",
        true,
    ),
    (
        "row_set_operation",
        "SELECT id, name FROM (VALUES (1, 'one'), (2, 'two')) AS left_values(id, name) EXCEPT SELECT id, name FROM (VALUES (2, 'two')) AS right_values(id, name) ORDER BY id",
        true,
    ),
    (
        "union_all_complex_values",
        "SELECT ARRAY[1, 2] AS values UNION ALL SELECT ARRAY[3, NULL]",
        false,
    ),
    (
        "cte_aggregate_projection",
        "WITH regional AS (SELECT region, SUM(actions) AS actions FROM {T} GROUP BY region) SELECT region, actions FROM regional ORDER BY region",
        true,
    ),
    (
        "bounded_recursive_cte",
        "WITH RECURSIVE numbers(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM numbers WHERE n < 5) SELECT n FROM numbers ORDER BY n",
        false,
    ),
    (
        "bounded_recursive_cte_descending",
        "WITH RECURSIVE countdown(n) AS (SELECT 5 UNION ALL SELECT n - 1 FROM countdown WHERE n > 1) SELECT n FROM countdown ORDER BY n",
        false,
    ),
    (
        "bounded_recursive_cte_multistep",
        "WITH RECURSIVE numbers(n) AS (SELECT 1 UNION ALL SELECT n + 2 FROM numbers WHERE n < 5) SELECT n FROM numbers ORDER BY n",
        false,
    ),
    (
        "bounded_recursive_cte_inferred_column",
        "WITH RECURSIVE numbers AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM numbers WHERE n < 5) SELECT n FROM numbers ORDER BY n",
        false,
    ),
    (
        "subquery_in",
        "SELECT COUNT(*) AS n FROM {T} WHERE country IN (SELECT country FROM {U} WHERE locale = 'ja-JP' GROUP BY country)",
        false,
    ),
    (
        "correlated_in_projected_key",
        "SELECT COUNT(*) AS n FROM {T} e WHERE e.user_id IN (SELECT i.user_id FROM {T} i WHERE i.user_id = e.user_id AND i.actions > 5)",
        false,
    ),
    (
        "correlated_in_distinct_projected_key",
        "SELECT COUNT(*) AS n FROM {T} e WHERE e.user_id IN (SELECT DISTINCT i.user_id FROM {T} i WHERE i.user_id = e.user_id AND i.actions > 5)",
        false,
    ),
    (
        "correlated_not_in_projected_key",
        "SELECT COUNT(*) AS n FROM {T} e WHERE e.user_id NOT IN (SELECT i.user_id FROM {T} i WHERE i.user_id = e.user_id AND i.actions > 5)",
        false,
    ),
    (
        "correlated_in_projected_key_positive_limit",
        "SELECT COUNT(*) AS n FROM {T} e WHERE e.user_id IN (SELECT i.user_id FROM {T} i WHERE i.user_id = e.user_id AND i.actions > 5 LIMIT 1)",
        false,
    ),
    (
        "correlated_not_in_projected_key_positive_limit",
        "SELECT COUNT(*) AS n FROM {T} e WHERE e.user_id NOT IN (SELECT i.user_id FROM {T} i WHERE i.user_id = e.user_id AND i.actions > 5 LIMIT 1)",
        false,
    ),
    (
        "correlated_in_projected_key_zero_limit",
        "SELECT COUNT(*) AS n FROM {T} e WHERE e.user_id IN (SELECT i.user_id FROM {T} i WHERE i.user_id = e.user_id AND i.actions > 5 LIMIT 0)",
        false,
    ),
    (
        "correlated_not_in_projected_key_zero_limit",
        "SELECT COUNT(*) AS n FROM {T} e WHERE e.user_id NOT IN (SELECT i.user_id FROM {T} i WHERE i.user_id = e.user_id AND i.actions > 5 LIMIT 0)",
        false,
    ),
    (
        "correlated_scalar_aggregate_positive_limit",
        "SELECT COUNT(*) AS n FROM {T} e WHERE e.actions > (SELECT AVG(i.actions) FROM {T} i WHERE i.user_id = e.user_id LIMIT 1)",
        false,
    ),
    (
        "correlated_in_ordered_positive_limit",
        "SELECT COUNT(*) AS n FROM {T} e WHERE e.user_id IN (SELECT i.user_id FROM {T} i WHERE i.user_id = e.user_id ORDER BY i.actions DESC LIMIT 1)",
        false,
    ),
    (
        "correlated_not_in_ordered_positive_limit",
        "SELECT COUNT(*) AS n FROM {T} e WHERE e.user_id NOT IN (SELECT i.user_id FROM {T} i WHERE i.user_id = e.user_id ORDER BY i.actions DESC LIMIT 1)",
        false,
    ),
    (
        "correlated_scalar_aggregate_zero_limit",
        "SELECT COUNT(*) AS n FROM {T} e WHERE e.actions > (SELECT AVG(i.actions) FROM {T} i WHERE i.user_id = e.user_id LIMIT 0)",
        false,
    ),
    (
        "correlated_scalar_aggregate_positive_offset",
        "SELECT COUNT(*) AS n FROM {T} e WHERE e.actions > (SELECT AVG(i.actions) FROM {T} i WHERE i.user_id = e.user_id OFFSET 1)",
        false,
    ),
    (
        "scalar_non_aggregate_positive_limit",
        "SELECT COUNT(*) AS n FROM {T} e WHERE e.actions > (SELECT i.actions FROM {T} i ORDER BY i.actions LIMIT 1)",
        false,
    ),
    (
        "scalar_non_aggregate_ordered_offset_limit",
        "SELECT COUNT(*) AS n FROM {T} e WHERE e.actions > (SELECT i.actions FROM {T} i ORDER BY i.actions OFFSET 1 LIMIT 1)",
        false,
    ),
    (
        "correlated_scalar_ordered_offset_limit",
        "SELECT COUNT(*) AS n FROM {T} e WHERE e.actions > (SELECT i.actions FROM {T} i WHERE i.user_id = e.user_id ORDER BY i.actions OFFSET 1 LIMIT 1)",
        false,
    ),
    (
        "correlated_in_residual",
        "SELECT COUNT(*) AS n FROM {T} e WHERE e.user_id IN (SELECT i.user_id FROM {T} i WHERE i.user_id = e.user_id AND i.actions > e.actions)",
        false,
    ),
    (
        "correlated_not_in_residual",
        "SELECT COUNT(*) AS n FROM {T} e WHERE e.user_id NOT IN (SELECT i.user_id FROM {T} i WHERE i.user_id = e.user_id AND i.actions > e.actions)",
        false,
    ),
    (
        "grouped_sum_avg_distinct",
        "SELECT region, SUM(DISTINCT actions) AS total, AVG(DISTINCT actions) AS average FROM {T} GROUP BY region ORDER BY region",
        true,
    ),
    (
        "grouped_min_max_distinct",
        "SELECT region, MIN(DISTINCT actions) AS minimum, MAX(DISTINCT actions) AS maximum FROM {T} GROUP BY region ORDER BY region",
        true,
    ),
    // A correlated EXISTS with a residual (Q21's shape): an event whose
    // user also has an event on the same day from another country, and
    // (NOT EXISTS) with no such event of more actions.
    (
        "exists_residual",
        "SELECT t.country, COUNT(*) AS n FROM {T} t WHERE t.event_date = '2026-07-04' AND EXISTS (SELECT * FROM {T} o WHERE o.user_id = t.user_id AND o.event_date = '2026-07-04' AND o.country <> t.country) GROUP BY t.country ORDER BY n DESC, t.country",
        true,
    ),
    (
        "not_exists_residual",
        "SELECT t.country, COUNT(*) AS n FROM {T} t WHERE t.event_date = '2026-07-04' AND NOT EXISTS (SELECT * FROM {T} o WHERE o.user_id = t.user_id AND o.event_date = '2026-07-04' AND o.country <> t.country AND o.actions > t.actions) GROUP BY t.country ORDER BY n DESC, t.country",
        true,
    ),
    (
        "arith_projection",
        "SELECT country, SUM(actions * 2 + sessions) AS x FROM {T} WHERE event_date = '2026-07-04' GROUP BY country ORDER BY x DESC, country LIMIT 3",
        true,
    ),
    (
        "expression_distinct_partition_key",
        "SELECT DISTINCT actions + 1 AS shifted FROM {T} ORDER BY shifted",
        true,
    ),
    (
        "expression_union_distinct_partition_key",
        "SELECT user_id + 1 AS shifted FROM {T} UNION SELECT user_id + 1 AS shifted FROM {U} ORDER BY shifted",
        true,
    ),
    (
        "expression_intersect_partition_key",
        "SELECT user_id + 1 AS shifted FROM {T} INTERSECT SELECT user_id + 1 AS shifted FROM {U} ORDER BY shifted",
        true,
    ),
    (
        "expression_except_partition_key",
        "SELECT 1 + 1 AS shifted FROM {T} EXCEPT SELECT 2 + 1 AS shifted FROM {T} ORDER BY shifted",
        true,
    ),
    (
        "expression_intersect_all_partition_key",
        "SELECT 1 + 1 AS shifted FROM {T} INTERSECT ALL SELECT 1 + 1 AS shifted FROM {U} ORDER BY shifted",
        true,
    ),
    (
        "expression_except_all_partition_key",
        "SELECT 1 + 1 AS shifted FROM {T} EXCEPT ALL SELECT 2 + 1 AS shifted FROM {T} ORDER BY shifted",
        true,
    ),
    (
        "string_concat",
        "SELECT country || ' / ' || region AS place, COUNT(*) AS n FROM {T} WHERE event_date = '2026-07-04' AND surface = 'Chat' GROUP BY country || ' / ' || region ORDER BY n DESC, place LIMIT 3",
        true,
    ),
    (
        "window_rank",
        "SELECT country, a, RANK() OVER (ORDER BY a DESC) AS r FROM (SELECT country, SUM(actions) AS a FROM {T} WHERE event_date = '2026-07-04' GROUP BY country) x ORDER BY r, country LIMIT 3",
        true,
    ),
    (
        "window_row_number_unpartitioned",
        "SELECT country, actions, ROW_NUMBER() OVER (ORDER BY actions DESC, country) AS rn FROM {T} WHERE event_date = '2026-07-04' ORDER BY rn, country LIMIT 6",
        true,
    ),
    (
        "window_named_spec",
        "SELECT country, ROW_NUMBER() OVER ranked AS rn, SUM(actions) OVER ranked AS running_actions FROM {T} WHERE event_date = '2026-07-04' WINDOW base AS (PARTITION BY region ORDER BY actions DESC, country ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW), ranked AS (base) ORDER BY rn, country LIMIT 6",
        true,
    ),
    (
        "window_percent_rank",
        "SELECT country, PERCENT_RANK() OVER (ORDER BY actions, country) AS p FROM {T} WHERE event_date = '2026-07-04' ORDER BY actions, country LIMIT 6",
        true,
    ),
    (
        "window_cume_dist",
        "SELECT country, CUME_DIST() OVER (ORDER BY actions, country) AS c FROM {T} WHERE event_date = '2026-07-04' ORDER BY actions, country LIMIT 6",
        true,
    ),
    (
        "window_nth_value",
        "SELECT country, NTH_VALUE(actions, 2) OVER (ORDER BY actions, country ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS n FROM {T} WHERE event_date = '2026-07-04' ORDER BY actions, country LIMIT 6",
        true,
    ),
    (
        "window_nth_value_ignore_nulls",
        "SELECT country, NTH_VALUE(industry, 2) IGNORE NULLS OVER (ORDER BY actions, country ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS n FROM {T} WHERE event_date = '2026-07-04' ORDER BY actions, country LIMIT 6",
        true,
    ),
    (
        "window_first_value_ignore_nulls",
        "SELECT country, FIRST_VALUE(industry) IGNORE NULLS OVER (ORDER BY actions, country) AS first_industry FROM {T} WHERE event_date = '2026-07-04' ORDER BY actions, country LIMIT 6",
        true,
    ),
    (
        "window_last_value_ignore_nulls",
        "SELECT country, LAST_VALUE(industry) IGNORE NULLS OVER (ORDER BY actions, country, industry NULLS LAST ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS last_industry FROM {T} WHERE event_date = '2026-07-04' ORDER BY actions, country, industry NULLS LAST LIMIT 6",
        true,
    ),
    (
        "window_lag_ignore_nulls",
        "SELECT country, LAG(industry) IGNORE NULLS OVER (ORDER BY actions, country, industry NULLS LAST) AS previous_industry FROM {T} WHERE event_date = '2026-07-04' ORDER BY actions, country, industry NULLS LAST LIMIT 6",
        true,
    ),
    (
        "window_lead_ignore_nulls",
        "SELECT country, LEAD(industry) IGNORE NULLS OVER (ORDER BY actions, country, industry NULLS LAST) AS next_industry FROM {T} WHERE event_date = '2026-07-04' ORDER BY actions, country, industry NULLS LAST LIMIT 6",
        true,
    ),
    (
        "window_lag_lead_ignore_nulls_with_defaults",
        "SELECT country, LAG(industry, 2, 'missing') IGNORE NULLS OVER (ORDER BY actions, country, industry NULLS LAST) AS previous_industry, LEAD(industry, 2, 'missing') IGNORE NULLS OVER (ORDER BY actions, country, industry NULLS LAST) AS next_industry FROM {T} WHERE event_date = '2026-07-04' ORDER BY actions, country, industry NULLS LAST LIMIT 6",
        true,
    ),
    (
        "qualify_partitioned_row_number",
        "SELECT country, region, actions, ROW_NUMBER() OVER (PARTITION BY region ORDER BY actions DESC, country) AS rn FROM {T} QUALIFY rn = 1 ORDER BY region, country",
        true,
    ),
    (
        "qualify_partitioned_nulls_first",
        "SELECT country, region, industry, ROW_NUMBER() OVER (PARTITION BY region ORDER BY industry NULLS FIRST, country) AS rn FROM {T} QUALIFY rn <= 2 ORDER BY region, rn, country",
        true,
    ),
    (
        "partitioned_window_frames_share_exchange",
        "SELECT country, region, actions, ROW_NUMBER() OVER (PARTITION BY region ORDER BY actions DESC, country) AS rn, SUM(actions) OVER (PARTITION BY region ORDER BY actions DESC, country ROWS BETWEEN 2 PRECEDING AND CURRENT ROW) AS rolling_actions FROM {T} ORDER BY region, rn, country LIMIT 12",
        true,
    ),
    (
        "partitioned_window_multi_key_frames",
        "SELECT country, region, platform, actions, ROW_NUMBER() OVER (PARTITION BY region, platform ORDER BY actions DESC, country) AS rn, SUM(actions) OVER (PARTITION BY platform, region ORDER BY actions DESC, country ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) AS rolling_actions FROM {T} WHERE event_date = '2026-07-04' ORDER BY region, platform, rn, country LIMIT 16",
        true,
    ),
    (
        "partitioned_window_different_orderings",
        "SELECT country, region, user_id, actions, RANK() OVER (PARTITION BY region ORDER BY actions DESC, country) AS by_actions, SUM(actions) OVER (PARTITION BY region ORDER BY country ASC RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS by_country FROM {T} ORDER BY region, country, actions, user_id LIMIT 16",
        true,
    ),
    (
        "count_star_filter_only",
        "SELECT COUNT(*) AS n FROM {T} WHERE surface = 'Chat' AND country = 'India' AND event_date >= '2026-07-20'",
        false,
    ),
    (
        "regexp_group_key",
        "SELECT REGEXP_REPLACE(country, '^([A-Z][a-z]+).*$', '$1') AS k, AVG(LENGTH(country)) AS l, COUNT(*) AS n, MIN(country) AS first FROM {T} WHERE country <> '' GROUP BY REGEXP_REPLACE(country, '^([A-Z][a-z]+).*$', '$1') HAVING COUNT(*) > 1000 ORDER BY l DESC, k LIMIT 6",
        true,
    ),
    (
        "regexp_projection",
        "SELECT REGEXP_REPLACE(surface, '[^A-Za-z]+', '_') AS s, region FROM {T} WHERE event_date = '2026-07-04' AND industry IS NULL ORDER BY s, region LIMIT 6",
        true,
    ),
    (
        "regexp_distinct",
        "SELECT DISTINCT REGEXP_REPLACE(platform, 'top|ile', '') AS p FROM {T} ORDER BY p",
        true,
    ),
    // The partitioned layout's keys: `region` and `industry` (nullable)
    // come from the paths there and from the file everywhere else. These
    // shapes fold to a decision on some files and a residual on others.
    (
        "partition_in_and_null",
        "SELECT COUNT(*) AS n FROM {T} WHERE region IN ('Asia', 'Europe') AND industry IS NULL",
        false,
    ),
    (
        "partition_not",
        "SELECT region, COUNT(*) AS n FROM {T} WHERE NOT (region = 'Asia' OR industry = 'Retail') GROUP BY region ORDER BY region",
        true,
    ),
    (
        "partition_range_text",
        "SELECT industry, SUM(actions) AS a FROM {T} WHERE region > 'M' AND region <= 'South America' GROUP BY industry ORDER BY industry",
        true,
    ),
    (
        "partition_keys_only",
        "SELECT region, industry, COUNT(*) AS n FROM {T} GROUP BY region, industry ORDER BY region, industry",
        true,
    ),
    (
        "partition_like_or_file_column",
        "SELECT COUNT(*) AS n FROM {T} WHERE region LIKE 'S%' OR actions > 38",
        false,
    ),
    (
        "partition_between_and_residual",
        "SELECT country, COUNT(*) AS n FROM {T} WHERE region BETWEEN 'Asia' AND 'Europe' AND industry IS NOT NULL AND sessions >= 3 GROUP BY country ORDER BY country",
        true,
    ),
    (
        "partition_ne_and_null_group",
        "SELECT industry, MIN(latency_p75_ms) AS lo FROM {T} WHERE region <> 'Africa' GROUP BY industry ORDER BY industry",
        true,
    ),
    (
        "count_if_grouped",
        "SELECT region, COUNT_IF(actions > 5) AS active FROM {T} GROUP BY region ORDER BY region",
        true,
    ),
];

/// Approximate cases: (name, statement, ordered, tolerance). Cells that
/// parse as numbers compare within `tolerance` of each other (relative to
/// the larger magnitude, absolute below one); lists element by element;
/// everything else exactly. HyperLogLog registers merge exactly, so a
/// distinct count is the same on every path and its tolerance is zero;
/// a KLL sketch merged from partials compacts differently from one built
/// in sequence, so a percentile's paths agree only within its rank error
/// — a tenth of the value over these uniform columns.
const APPROXIMATE_CASES: &[(&str, &str, bool, f64)] = &[
    (
        "approx_distinct_global",
        "SELECT APPROX_COUNT_DISTINCT(user_id) AS u, APPROX_DISTINCT(country) AS c, COUNT(DISTINCT user_id) AS exact FROM {T}",
        false,
        0.0,
    ),
    (
        "approx_distinct_requested_precision",
        "SELECT region, APPROX_DISTINCT(user_id, 0.0040625) AS u, APPROX_DISTINCT(user_id, DOUBLE '0.01') AS v FROM {T} GROUP BY region ORDER BY region",
        true,
        0.0,
    ),
    (
        "approx_distinct_grouped_and_filtered",
        "SELECT region, APPROX_COUNT_DISTINCT(user_id) AS u, COUNT(*) AS n FROM {T} WHERE actions > 5 GROUP BY region ORDER BY region",
        true,
        0.0,
    ),
    (
        "approx_count_distinct_filter",
        "SELECT region, APPROX_COUNT_DISTINCT(user_id) FILTER (WHERE actions > 5) AS active_users FROM {T} GROUP BY region ORDER BY region",
        true,
        0.1,
    ),
    (
        "weighted_percentile_grouped",
        "SELECT platform, APPROX_PERCENTILE(actions, 2, 0.5) AS p50, APPROX_PERCENTILE(actions, 2, ARRAY[0.1, 0.9]) AS tail FROM {T} GROUP BY platform ORDER BY platform",
        true,
        0.1,
    ),
    (
        "approx_percentile_grouped",
        "SELECT platform, APPROX_PERCENTILE(latency_p75_ms, 0.5) AS p50, APPROX_PERCENTILE(latency_p75_ms, ARRAY[0.9, 0.99]) AS tail FROM {T} GROUP BY platform ORDER BY platform",
        true,
        0.1,
    ),
    (
        "approx_percentile_global_expression",
        "SELECT APPROX_PERCENTILE(duration_sec, 0.25) + 1 AS q1 FROM {T}",
        false,
        0.1,
    ),
    (
        "approx_percentile_filter",
        "SELECT APPROX_PERCENTILE(latency_p75_ms, 0.95) FILTER (WHERE actions > 5) AS p95 FROM {T}",
        false,
        0.1,
    ),
    (
        "approx_percentile_array_filter",
        "SELECT APPROX_PERCENTILE(latency_p75_ms, ARRAY[0.5, 0.95]) FILTER (WHERE actions > 5) AS percentiles FROM {T}",
        false,
        0.1,
    ),
    (
        "approx_percentile_array_filter_grouped",
        "SELECT region, APPROX_PERCENTILE(latency_p75_ms, ARRAY[0.5, 0.95]) FILTER (WHERE actions > 5) AS percentiles FROM {T} GROUP BY region ORDER BY region",
        false,
        0.1,
    ),
    (
        "approx_most_frequent_bigint_global",
        "SELECT APPROX_MOST_FREQUENT(5, user_id, 1024) FROM {T}",
        false,
        0.0,
    ),
    (
        "approx_most_frequent_integer_global",
        "SELECT APPROX_MOST_FREQUENT(5, CAST(user_id AS INTEGER), 1024) FROM {T}",
        false,
        0.0,
    ),
    (
        "approx_most_frequent_varchar_global",
        "SELECT APPROX_MOST_FREQUENT(5, country, 64) FROM {T}",
        false,
        0.0,
    ),
    (
        "approx_most_frequent_bigint_grouped",
        "SELECT region, APPROX_MOST_FREQUENT(5, user_id, 1024) FROM {T} GROUP BY region ORDER BY region",
        true,
        0.0,
    ),
    (
        "approx_most_frequent_bigint_filter",
        "SELECT APPROX_MOST_FREQUENT(5, user_id, 1024) FILTER (WHERE actions > 5) FROM {T}",
        false,
        0.0,
    ),
];

/// Whether two canonical rows differ beyond `tolerance` (see
/// [`APPROXIMATE_CASES`]); zero tolerance is the exact comparison.
fn rows_differ(left: &[String], right: &[String], tolerance: f64) -> bool {
    if tolerance == 0.0 {
        return left != right;
    }
    if left.len() != right.len() {
        return true;
    }
    left.iter().zip(right).any(|(left, right)| {
        let (left, right) = (left.split('\u{1f}'), right.split('\u{1f}'));
        left.zip(right).any(|(a, b)| {
            if a == b {
                return false;
            }
            let numbers = |cell: &str| -> Option<Vec<f64>> {
                cell.trim_matches(|c| c == '[' || c == ']')
                    .split(',')
                    .map(|item| item.trim().parse::<f64>().ok())
                    .collect()
            };
            match (numbers(a), numbers(b)) {
                (Some(a), Some(b)) if a.len() == b.len() => a
                    .iter()
                    .zip(&b)
                    .any(|(a, b)| (a - b).abs() > tolerance * a.abs().max(b.abs()).max(1.0)),
                _ => true,
            }
        })
    })
}

const SURFACES: [&str; 6] = [
    "API",
    "Chart Builder",
    "Chat",
    "Dashboard",
    "Export",
    "SQL Lab",
];
const PLATFORMS: [&str; 3] = ["Desktop", "Mobile", "Web"];
const LICENSES: [&str; 3] = ["Free", "Pro", "Enterprise"];
const SEGMENTS: [&str; 4] = ["SMB", "Mid-market", "Enterprise", "Public"];
const INDUSTRIES: [&str; 5] = ["Technology", "Government", "Logistics", "Retail", "Finance"];
const REGIONS: [&str; 6] = [
    "Africa",
    "Asia",
    "Europe",
    "North America",
    "Oceania",
    "South America",
];
const COUNTRIES: [(&str, &str); 12] = [
    ("Kenya", "Africa"),
    ("Nigeria", "Africa"),
    ("Japan", "Asia"),
    ("India", "Asia"),
    ("Germany", "Europe"),
    ("United Kingdom", "Europe"),
    ("United States", "North America"),
    ("Canada", "North America"),
    ("Australia", "Oceania"),
    ("Brazil", "South America"),
    ("Argentina", "South America"),
    ("France", "Europe"),
];
const LOCALES: [&str; 5] = ["en-US", "en-GB", "ja-JP", "hi-IN", "de-DE"];
const ROWS: usize = 24_000;
const USERS: i64 = 900;
/// Days since the epoch for 2026-07-01.
const JULY_FIRST_2026: i32 = 20_635;

/// A deterministic mixer: the same rows on every run and machine.
fn mix(seed: u64) -> u64 {
    let mut value = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    value ^= value >> 29;
    value = value.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    value ^ (value >> 32)
}

struct Columns {
    names: Vec<&'static str>,
    text: BTreeMap<&'static str, Vec<Option<String>>>,
    ints: BTreeMap<&'static str, Vec<i64>>,
    dates: Vec<i32>,
}

fn events() -> Columns {
    let mut text: BTreeMap<&'static str, Vec<Option<String>>> = BTreeMap::new();
    let mut ints: BTreeMap<&'static str, Vec<i64>> = BTreeMap::new();
    let mut dates = Vec::with_capacity(ROWS);
    for row in 0..ROWS as u64 {
        let pick = |salt: u64, modulo: usize| (mix(row * 31 + salt) % modulo as u64) as usize;
        let (country, region) = COUNTRIES[pick(1, COUNTRIES.len())];
        text.entry("surface")
            .or_default()
            .push(Some(SURFACES[pick(2, SURFACES.len())].into()));
        text.entry("platform")
            .or_default()
            .push(Some(PLATFORMS[pick(3, PLATFORMS.len())].into()));
        text.entry("license")
            .or_default()
            .push(Some(LICENSES[pick(4, LICENSES.len())].into()));
        text.entry("segment")
            .or_default()
            .push(Some(SEGMENTS[pick(5, SEGMENTS.len())].into()));
        text.entry("industry")
            .or_default()
            .push((pick(6, 9) != 0).then(|| INDUSTRIES[pick(7, INDUSTRIES.len())].into()));
        text.entry("region").or_default().push(Some(region.into()));
        text.entry("country")
            .or_default()
            .push(Some(country.into()));
        ints.entry("user_id")
            .or_default()
            .push(pick(8, USERS as usize) as i64);
        ints.entry("actions").or_default().push(pick(9, 40) as i64);
        ints.entry("sessions")
            .or_default()
            .push(pick(10, 5) as i64 + 1);
        ints.entry("duration_sec")
            .or_default()
            .push(pick(11, 3_000) as i64 + 50);
        ints.entry("latency_p75_ms")
            .or_default()
            .push(pick(12, 2_951) as i64 + 50);
        ints.entry("errors")
            .or_default()
            .push(if pick(13, 20) == 0 {
                pick(14, 4) as i64
            } else {
                0
            });
        ints.entry("queries_run")
            .or_default()
            .push(pick(15, 25) as i64);
        dates.push(JULY_FIRST_2026 + pick(16, 31) as i32);
    }
    assert!(
        REGIONS
            .iter()
            .all(|region| COUNTRIES.iter().any(|(_, r)| r == region))
    );
    Columns {
        names: vec![
            "user_id",
            "surface",
            "platform",
            "license",
            "segment",
            "industry",
            "region",
            "country",
            "event_date",
            "actions",
            "sessions",
            "duration_sec",
            "latency_p75_ms",
            "errors",
            "queries_run",
        ],
        text,
        ints,
        dates,
    }
}

fn users() -> Columns {
    let mut text: BTreeMap<&'static str, Vec<Option<String>>> = BTreeMap::new();
    let mut ints: BTreeMap<&'static str, Vec<i64>> = BTreeMap::new();
    for user in 0..USERS {
        let pick =
            |salt: u64, modulo: usize| (mix(user as u64 * 17 + salt) % modulo as u64) as usize;
        ints.entry("user_id").or_default().push(user);
        text.entry("locale")
            .or_default()
            .push(Some(LOCALES[pick(1, LOCALES.len())].into()));
        text.entry("country")
            .or_default()
            .push(Some(COUNTRIES[pick(2, COUNTRIES.len())].0.into()));
    }
    Columns {
        names: vec!["user_id", "locale", "country"],
        text,
        ints,
        dates: Vec::new(),
    }
}

/// The columns as one batch: text as dictionaries or plain strings.
fn batch(columns: &Columns, dictionary: bool) -> RecordBatch {
    let mut fields = Vec::new();
    let mut arrays: Vec<ArrayRef> = Vec::new();
    for name in &columns.names {
        if let Some(values) = columns.text.get(name) {
            if dictionary {
                let mut builder = StringDictionaryBuilder::<Int32Type>::new();
                for value in values {
                    builder.append_option(value.as_deref());
                }
                fields.push(Field::new(
                    *name,
                    DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8)),
                    true,
                ));
                arrays.push(Arc::new(builder.finish()));
            } else {
                fields.push(Field::new(*name, DataType::Utf8, true));
                arrays.push(Arc::new(StringArray::from_iter(
                    values.iter().map(|v| v.as_deref()),
                )));
            }
        } else if let Some(values) = columns.ints.get(name) {
            fields.push(Field::new(*name, DataType::Int64, false));
            arrays.push(Arc::new(Int64Array::from(values.clone())));
        } else {
            assert_eq!(*name, "event_date");
            fields.push(Field::new(*name, DataType::Date32, false));
            arrays.push(Arc::new(Date32Array::from(columns.dates.clone())));
        }
    }
    RecordBatch::try_new(Arc::new(Schema::new(fields)), arrays).unwrap()
}

fn write(directory: &std::path::Path, file: &str, batch: &RecordBatch) -> TableMeta {
    let path = directory.join(file);
    let properties = WriterProperties::builder()
        .set_max_row_group_size(4_096)
        .build();
    let mut writer = ArrowWriter::try_new(
        File::create(&path).unwrap(),
        batch.schema(),
        Some(properties),
    )
    .unwrap();
    writer.write(batch).unwrap();
    writer.close().unwrap();
    TableMeta {
        name: file.trim_end_matches(".parquet").to_owned(),
        arrow_schema: batch.schema(),
        location: file.to_owned(),
        access: AccessPattern::Shortcut,
        format: DataFormat::Parquet,
    }
}

/// The batch as a directory table: `parts` files of consecutive rows, plus
/// the marker and hidden files a writer leaves behind.
fn write_directory(
    directory: &std::path::Path,
    name: &str,
    batch: &RecordBatch,
    parts: usize,
) -> TableMeta {
    let table = directory.join(name);
    std::fs::create_dir_all(&table).unwrap();
    let rows_per_part = batch.num_rows().div_ceil(parts);
    for part in 0..parts {
        let offset = part * rows_per_part;
        let length = rows_per_part.min(batch.num_rows() - offset);
        write(
            &table,
            &format!("part-{part:05}.parquet"),
            &batch.slice(offset, length),
        );
    }
    std::fs::write(table.join("_SUCCESS"), b"").unwrap();
    TableMeta {
        name: name.to_owned(),
        arrow_schema: batch.schema(),
        location: name.to_owned(),
        access: AccessPattern::Shortcut,
        format: DataFormat::Parquet,
    }
}

/// The batch as a Hive-partitioned directory table: one file per
/// combination of the `keys` values, under `key=value` directories (a
/// NULL under Hive's default partition), the key columns absent from the
/// files. The catalog schema is what the directory reader serves: the file
/// columns, then the keys as read from the paths.
fn write_partitioned(
    directory: &std::path::Path,
    name: &str,
    batch: &RecordBatch,
    keys: &[&str],
) -> TableMeta {
    let table = directory.join(name);
    std::fs::create_dir_all(&table).unwrap();
    let key_columns = keys
        .iter()
        .map(|key| {
            cast(batch.column_by_name(key).unwrap(), &DataType::Utf8)
                .unwrap()
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap()
                .clone()
        })
        .collect::<Vec<_>>();
    let file_indices = (0..batch.num_columns())
        .filter(|index| !keys.contains(&batch.schema().field(*index).name().as_str()))
        .collect::<Vec<_>>();
    let mut groups: BTreeMap<Vec<Option<String>>, Vec<u32>> = BTreeMap::new();
    for row in 0..batch.num_rows() {
        let values = key_columns
            .iter()
            .map(|column| column.is_valid(row).then(|| column.value(row).to_owned()))
            .collect::<Vec<_>>();
        groups.entry(values).or_default().push(row as u32);
    }
    for (values, rows) in groups {
        let mut partition = table.clone();
        for (key, value) in keys.iter().zip(&values) {
            partition.push(format!(
                "{key}={}",
                value
                    .as_deref()
                    .unwrap_or(kaveon_storage::HIVE_DEFAULT_PARTITION)
            ));
        }
        std::fs::create_dir_all(&partition).unwrap();
        let rows = arrow::compute::take(
            &arrow::array::StructArray::from(batch.project(&file_indices).unwrap()),
            &arrow::array::UInt32Array::from(rows),
            None,
        )
        .unwrap();
        let rows = RecordBatch::from(
            rows.as_any()
                .downcast_ref::<arrow::array::StructArray>()
                .unwrap(),
        );
        write(&partition, "part-00000.parquet", &rows);
    }
    std::fs::write(table.join("_SUCCESS"), b"").unwrap();
    let schema = kaveon_storage::ParquetReader::new(&table)
        .metadata()
        .unwrap()
        .schema;
    TableMeta {
        name: name.to_owned(),
        arrow_schema: schema,
        location: name.to_owned(),
        access: AccessPattern::Shortcut,
        format: DataFormat::Parquet,
    }
}

/// The batch as a clustered directory table: the rows sorted by
/// `clustered_by`, written by the clustered writer in row groups of 4 096
/// rows and files of at most 64 KiB, with Bloom filters on `bloom`.
fn write_clustered(
    directory: &std::path::Path,
    name: &str,
    batch: &RecordBatch,
    clustered_by: &[&str],
    bloom: &[&str],
) -> TableMeta {
    let table = directory.join(name);
    let columns = clustered_by
        .iter()
        .map(|column| arrow::compute::SortColumn {
            values: Arc::clone(batch.column(batch.schema().index_of(column).unwrap())),
            options: Some(arrow::compute::SortOptions {
                descending: false,
                nulls_first: false,
            }),
        })
        .collect::<Vec<_>>();
    let indices = arrow::compute::lexsort_to_indices(&columns, None).unwrap();
    let sorted = RecordBatch::try_new(
        batch.schema(),
        batch
            .columns()
            .iter()
            .map(|column| arrow::compute::take(column, &indices, None).unwrap())
            .collect(),
    )
    .unwrap();
    let layout = ClusteringLayout::new(
        clustered_by
            .iter()
            .map(|column| (*column).to_owned())
            .collect(),
        bloom.iter().map(|column| (*column).to_owned()).collect(),
    )
    .with_max_row_group_rows(4_096)
    .with_target_file_bytes(Some(64 * 1024));
    let mut writer = ClusteredParquetWriter::new(
        layout,
        batch.schema(),
        FileNaming::Parts {
            prefix: "part-clustered".into(),
        },
        Box::new(LocalDirectorySink::new(&table).unwrap()),
    )
    .unwrap();
    for offset in (0..sorted.num_rows()).step_by(1_000) {
        writer
            .write(&sorted.slice(offset, 1_000.min(sorted.num_rows() - offset)))
            .unwrap();
    }
    let files = writer.finish().unwrap();
    assert!(
        files.len() > 1,
        "the clustered layout spans files: {files:?}"
    );
    TableMeta {
        name: name.to_owned(),
        arrow_schema: batch.schema(),
        location: name.to_owned(),
        access: AccessPattern::Shortcut,
        format: DataFormat::Parquet,
    }
}

/// The batch with `keys` moved to the end, in the order given: the column
/// order a partitioned directory table presents.
fn keys_last(batch: &RecordBatch, keys: &[&str]) -> RecordBatch {
    let mut indices = (0..batch.num_columns())
        .filter(|index| !keys.contains(&batch.schema().field(*index).name().as_str()))
        .collect::<Vec<_>>();
    indices.extend(keys.iter().map(|key| batch.schema().index_of(key).unwrap()));
    batch.project(&indices).unwrap()
}

/// Rows as text, one string per row, so both encodings, every layout and
/// both paths compare alike.
pub(crate) fn canonical_rows(batches: &[RecordBatch], ordered: bool) -> Vec<String> {
    let mut rows = Vec::new();
    for batch in batches {
        for row in 0..batch.num_rows() {
            let cells = batch
                .columns()
                .iter()
                .map(|column| {
                    if column.is_null(row) {
                        "NULL".to_owned()
                    } else {
                        arrow::util::display::array_value_to_string(column, row)
                            .expect("Arrow can display every differential result value")
                    }
                })
                .collect::<Vec<_>>();
            rows.push(cells.join("\u{1f}"));
        }
    }
    if !ordered {
        rows.sort();
    }
    rows
}

fn drain(operator: &mut dyn BatchOperator) -> Vec<RecordBatch> {
    let mut batches = Vec::new();
    while let Some(batch) = operator.next_batch().unwrap() {
        batches.push(batch);
    }
    batches
}

/// A multi-array UNNEST must preserve Trino's row shape through the fragment
/// path: shorter arrays are padded with NULL and ordinality counts the output
/// rows after padding. This is a leaf relation, but it still exercises the
/// distributed planner/compiler boundary rather than only the local operator.
#[test]
fn distributed_multi_array_unnest_matches_trino_padding() {
    let directory = std::env::temp_dir().join(format!("kaveon-unnest-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT * FROM UNNEST(ARRAY[1, 2, 3], ARRAY['a', 'b']) WITH ORDINALITY AS t(id, label, ord) ORDER BY ord";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-unnest", 16 << 20).unwrap();
    let batches = execute_distributed(statement, &plan, &manager, 3, &pool)
        .unwrap_or_else(|error| panic!("{statement}: {error}"));
    assert_eq!(
        canonical_rows(&batches, true),
        vec!["1\u{1f}a\u{1f}1", "2\u{1f}b\u{1f}2", "3\u{1f}NULL\u{1f}3",]
    );
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// ARRAY_AGG must retain the value and its independent sort key through
/// partial aggregation and the serialized three-worker exchange. SQL leaves
/// the relative order of tied keys unspecified, so both valid tie orders are
/// accepted while ASC/DESC, NULLS placement, null elements and List<BIGINT>
/// schema are checked exactly.
#[test]
fn distributed_array_agg_orders_typed_values_with_nulls_and_ties() {
    let directory = std::env::temp_dir().join(format!("kaveon-array-agg-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let pool = QueryMemoryPool::new("distributed-array-agg", 16 << 20).unwrap();
    let input = "(VALUES (CAST(2 AS BIGINT), CAST(2 AS BIGINT)), \
        (CAST(NULL AS BIGINT), CAST(1 AS BIGINT)), \
        (CAST(2 AS BIGINT), CAST(1 AS BIGINT)), \
        (CAST(3 AS BIGINT), CAST(3 AS BIGINT)), \
        (CAST(9 AS BIGINT), CAST(NULL AS BIGINT))) AS t(x, y)";

    for (ordering, expected) in [
        (
            "ORDER BY y ASC NULLS LAST",
            [
                vec![None, Some(2), Some(2), Some(3), Some(9)],
                vec![Some(2), None, Some(2), Some(3), Some(9)],
            ],
        ),
        (
            "ORDER BY y ASC NULLS FIRST",
            [
                vec![Some(9), None, Some(2), Some(2), Some(3)],
                vec![Some(9), Some(2), None, Some(2), Some(3)],
            ],
        ),
        (
            "ORDER BY y DESC NULLS LAST",
            [
                vec![Some(3), Some(2), None, Some(2), Some(9)],
                vec![Some(3), Some(2), Some(2), None, Some(9)],
            ],
        ),
    ] {
        let statement = format!("SELECT ARRAY_AGG(x {ordering}) AS agg_result FROM {input}");
        let plan = bound_plan(&statement, &manager);
        let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
            .unwrap_or_else(|error| panic!("{statement} local: {error}"));
        let local_batches = drain(local.operator.as_mut());
        drop(local);
        let distributed_batches = execute_distributed(&statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}"));

        for batches in [&local_batches, &distributed_batches] {
            assert_eq!(batches.len(), 1, "{statement}");
            let result = &batches[0];
            let expected_type = DataType::List(Arc::new(Field::new("item", DataType::Int64, true)));
            assert_eq!(
                result.schema().field(0).data_type(),
                &expected_type,
                "{statement}"
            );
            let list = result
                .column(0)
                .as_any()
                .downcast_ref::<arrow::array::ListArray>()
                .unwrap();
            assert_eq!(list.len(), 1, "{statement}");
            let items = list.value(0);
            let items = items
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("ARRAY_AGG item type is BIGINT");
            let actual = (0..items.len())
                .map(|index| (!items.is_null(index)).then(|| items.value(index)))
                .collect::<Vec<_>>();
            assert!(
                expected.iter().any(|candidate| candidate == &actual),
                "{statement}: unexpected ARRAY_AGG result {actual:?}"
            );
        }
        assert_eq!(pool.snapshot().current_bytes, 0, "{statement}");
    }
    let _ = std::fs::remove_dir_all(directory);
}

/// ARRAY_AGG FILTER excludes rows whose predicate is FALSE or NULL while
/// retaining NULL values from rows whose predicate is TRUE. Keep an
/// unfiltered call over the same value argument in the same projection to
/// ensure binding and distributed partial/final states remain distinct.
#[test]
fn array_agg_filter_preserves_included_nulls_locally_and_across_workers() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-array-agg-filter-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let pool = QueryMemoryPool::new("array-agg-filter", 16 << 20).unwrap();
    let statement = "SELECT ARRAY_AGG(v ORDER BY ord) FILTER (WHERE keep) AS kept_values, \
        ARRAY_AGG(v ORDER BY ord) AS all_values \
        FROM (VALUES \
            (CAST(1 AS BIGINT), CAST(true AS BOOLEAN), 1), \
            (CAST(NULL AS BIGINT), CAST(true AS BOOLEAN), 2), \
            (CAST(2 AS BIGINT), CAST(false AS BOOLEAN), 3), \
            (CAST(NULL AS BIGINT), CAST(false AS BOOLEAN), 4), \
            (CAST(3 AS BIGINT), CAST(NULL AS BOOLEAN), 5) \
        ) AS t(v, keep, ord)";
    let plan = bound_plan(statement, &manager);
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let local_batches = drain(local.operator.as_mut());
    drop(local);
    let distributed_batches = execute_distributed(statement, &plan, &manager, 3, &pool)
        .unwrap_or_else(|error| panic!("{statement} distributed: {error}"));

    for batches in [&local_batches, &distributed_batches] {
        assert_eq!(batches.len(), 1, "{statement}");
        let result = &batches[0];
        let expected_type = DataType::List(Arc::new(Field::new("item", DataType::Int64, true)));
        assert_eq!(result.schema().field(0).data_type(), &expected_type);
        assert_eq!(result.schema().field(1).data_type(), &expected_type);
        let values_at = |column: usize| {
            let list = result
                .column(column)
                .as_any()
                .downcast_ref::<arrow::array::ListArray>()
                .expect("ARRAY_AGG returns a ListArray");
            let items = list.value(0);
            let items = items
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("ARRAY_AGG result elements are BIGINT");
            (0..items.len())
                .map(|index| (!items.is_null(index)).then(|| items.value(index)))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            values_at(0),
            vec![Some(1), None],
            "filtered included-NULL result"
        );
        assert_eq!(
            values_at(1),
            vec![Some(1), None, Some(2), None, Some(3)],
            "unfiltered result over the same argument",
        );
    }
    assert_eq!(pool.snapshot().current_bytes, 0, "{statement}");
    let _ = std::fs::remove_dir_all(directory);
}

/// Filtered calls with identical values/predicates but distinct order keys
/// have distinct projection identities and preserve their own ordering.
#[test]
fn array_agg_filter_projection_identity_keeps_distinct_order_keys() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-array-agg-filter-order-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let pool = QueryMemoryPool::new("array-agg-filter-order", 16 << 20).unwrap();
    let statement = "SELECT ARRAY_AGG(v ORDER BY a) FILTER (WHERE keep) AS by_a, \
        ARRAY_AGG(v ORDER BY b) FILTER (WHERE keep) AS by_b \
        FROM (VALUES \
            (CAST(20 AS BIGINT), 1, 2, CAST(true AS BOOLEAN)), \
            (CAST(10 AS BIGINT), 2, 1, CAST(true AS BOOLEAN)), \
            (CAST(30 AS BIGINT), 0, 0, CAST(false AS BOOLEAN)) \
        ) AS t(v, a, b, keep)";
    let plan = bound_plan(statement, &manager);
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let local_batches = drain(local.operator.as_mut());
    drop(local);
    let distributed_batches = execute_distributed(statement, &plan, &manager, 3, &pool)
        .unwrap_or_else(|error| panic!("{statement} distributed: {error}"));

    for batches in [&local_batches, &distributed_batches] {
        assert_eq!(batches.len(), 1, "{statement}");
        let result = &batches[0];
        let array_values = |column: usize| {
            let list = result
                .column(column)
                .as_any()
                .downcast_ref::<arrow::array::ListArray>()
                .expect("ARRAY_AGG returns a ListArray");
            let values = list.value(0);
            let values = values
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("ARRAY_AGG values are BIGINT");
            (0..values.len())
                .map(|index| values.value(index))
                .collect::<Vec<_>>()
        };
        assert_eq!(array_values(0), vec![20, 10], "ORDER BY a result");
        assert_eq!(array_values(1), vec![10, 20], "ORDER BY b result");
    }
    assert_eq!(pool.snapshot().current_bytes, 0, "{statement}");
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_array_agg_distinct_deduplicates_across_workers() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-array-agg-distinct-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let pool = QueryMemoryPool::new("distributed-array-agg-distinct", 16 << 20).unwrap();
    let statement = "SELECT ARRAY_AGG(DISTINCT x ORDER BY x ASC NULLS FIRST) AS agg_result \
        FROM (VALUES (CAST(2 AS BIGINT)), (CAST(NULL AS BIGINT)), (CAST(2 AS BIGINT)), \
        (CAST(1 AS BIGINT)), (CAST(NULL AS BIGINT))) AS t(x)";
    let mut plan =
        kaveon_sql::logical_plan::trino_logical_plan(statement, &[], &HashMap::new(), false)
            .unwrap_or_else(|error| panic!("{statement} Trino lowering: {error}"));
    crate::planner::qualify_tables(&mut plan, "lake", "events");
    let plan = kaveon_optim::binder::bind(plan, &manager)
        .unwrap_or_else(|error| panic!("{statement} binding: {error}"));
    let plan = kaveon_optim::rules::push_filter_down(plan);
    let plan = kaveon_optim::rules::push_projection_down(plan);
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let local_batches = drain(local.operator.as_mut());
    drop(local);
    let distributed_batches = execute_distributed(statement, &plan, &manager, 3, &pool)
        .unwrap_or_else(|error| panic!("{statement} distributed: {error}"));
    let expected_type = DataType::List(Arc::new(Field::new("item", DataType::Int64, true)));
    let expected = [None, Some(1), Some(2)];
    for batches in [&local_batches, &distributed_batches] {
        assert_eq!(batches.len(), 1, "{statement}");
        let batch = &batches[0];
        assert_eq!(batch.schema().field(0).data_type(), &expected_type);
        let list = batch
            .column(0)
            .as_any()
            .downcast_ref::<arrow::array::ListArray>()
            .unwrap();
        let values = list.value(0);
        let values = values.as_primitive::<arrow::datatypes::Int64Type>();
        let actual = (0..values.len())
            .map(|index| (!values.is_null(index)).then(|| values.value(index)))
            .collect::<Vec<_>>();
        assert_eq!(actual, expected, "{statement}");
    }
    assert_eq!(pool.snapshot().current_bytes, 0, "{statement}");
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn computed_group_key_having_matches_filtered_local_and_distributed_results() {
    let directory = std::env::temp_dir().join(format!(
        "computed-group-key-having-{}",
        uuid::Uuid::new_v4()
    ));
    let manager = events_catalog(&directory);
    let pool = QueryMemoryPool::new("computed-group-key-having", 32 << 20).unwrap();
    let having = "SELECT UPPER(surface) AS normalized, COUNT(*) AS n FROM events \
        GROUP BY UPPER(surface) HAVING UPPER(surface) = 'API' AND COUNT(*) > 0 \
        ORDER BY normalized";
    let filtered = "SELECT UPPER(surface) AS normalized, COUNT(*) AS n FROM events \
        WHERE UPPER(surface) = 'API' GROUP BY UPPER(surface) HAVING COUNT(*) > 0 \
        ORDER BY normalized";

    let run = |statement: &str| {
        let plan = bound_plan(statement, &manager);
        let mut planned = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
            .unwrap_or_else(|error| panic!("{statement} local: {error}"));
        let local = canonical_rows(&drain(planned.operator.as_mut()), true);
        drop(planned);
        assert_eq!(pool.snapshot().current_bytes, 0, "{statement} local leaked");
        let distributed = execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}"));
        let distributed = canonical_rows(&distributed, true);
        assert_eq!(
            pool.snapshot().current_bytes,
            0,
            "{statement} distributed leaked"
        );
        (local, distributed)
    };

    let (having_local, having_distributed) = run(having);
    let (filtered_local, filtered_distributed) = run(filtered);
    assert_eq!(having_local, filtered_local, "HAVING versus input filter");
    assert_eq!(
        having_distributed, filtered_distributed,
        "distributed result"
    );
    assert_eq!(having_local, having_distributed, "local versus distributed");
    assert_eq!(having_local.len(), 1, "the API group should be present");
    assert!(having_local[0].starts_with("API\u{1f}"), "{having_local:?}");
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn statistical_distinct_matches_local_and_three_worker_execution() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-statistical-distinct-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let pool = QueryMemoryPool::new("statistical-distinct", 16 << 20).unwrap();
    let statement = "SELECT STDDEV_SAMP(DISTINCT x) AS sample_stddev, \
        VAR_POP(DISTINCT x) AS population_variance FROM \
        (VALUES (CAST(1 AS DOUBLE)), (CAST(1 AS DOUBLE)), (CAST(2 AS DOUBLE)), \
        (CAST(3 AS DOUBLE)), (CAST(NULL AS DOUBLE))) AS t(x)";
    let mut plan =
        kaveon_sql::logical_plan::trino_logical_plan(statement, &[], &HashMap::new(), false)
            .unwrap_or_else(|error| panic!("{statement} Trino lowering: {error}"));
    crate::planner::qualify_tables(&mut plan, "lake", "events");
    let plan = kaveon_optim::binder::bind(plan, &manager)
        .unwrap_or_else(|error| panic!("{statement} binding: {error}"));
    let plan = kaveon_optim::rules::push_filter_down(plan);
    let plan = kaveon_optim::rules::push_projection_down(plan);
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let local_batches = drain(local.operator.as_mut());
    drop(local);
    let distributed_batches = execute_distributed(statement, &plan, &manager, 3, &pool)
        .unwrap_or_else(|error| panic!("{statement} distributed: {error}"));

    for batches in [&local_batches, &distributed_batches] {
        assert_eq!(batches.len(), 1, "{statement}");
        let result = &batches[0];
        assert_eq!(result.num_rows(), 1, "{statement}");
        assert_eq!(
            result
                .schema()
                .fields()
                .iter()
                .map(|field| field.data_type())
                .collect::<Vec<_>>(),
            vec![&DataType::Float64, &DataType::Float64],
            "{statement}"
        );
        let sample_stddev = result
            .column(0)
            .as_primitive::<arrow::datatypes::Float64Type>()
            .value(0);
        let population_variance = result
            .column(1)
            .as_primitive::<arrow::datatypes::Float64Type>()
            .value(0);
        assert!((sample_stddev - 1.0).abs() < 1e-12, "{statement}");
        assert!(
            (population_variance - 2.0 / 3.0).abs() < 1e-12,
            "{statement}"
        );
    }
    assert_eq!(pool.snapshot().current_bytes, 0, "{statement}");
    let _ = std::fs::remove_dir_all(directory);
}

/// Multiple ARRAY_AGG sort keys must survive planning and distributed merge.
/// The second key resolves ties on the first, with each key retaining its own
/// direction and explicit NULL placement.
#[test]
fn distributed_array_agg_orders_by_multiple_keys_with_null_placement() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-array-agg-multikey-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let pool = QueryMemoryPool::new("distributed-array-agg-multikey", 16 << 20).unwrap();
    let statement = "SELECT ARRAY_AGG(x ORDER BY y ASC NULLS LAST, z DESC NULLS LAST) AS agg_result \
        FROM (VALUES (10, 2, 1), (20, 2, 3), (30, CAST(NULL AS INTEGER), 9), \
        (40, 1, CAST(NULL AS INTEGER)), (50, 2, CAST(NULL AS INTEGER))) AS t(x, y, z)";
    let expected = [Some(40), Some(20), Some(10), Some(50), Some(30)];
    let mut plan =
        kaveon_sql::logical_plan::trino_logical_plan(statement, &[], &HashMap::new(), false)
            .unwrap_or_else(|error| panic!("{statement} Trino lowering: {error}"));
    crate::planner::qualify_tables(&mut plan, "lake", "events");
    let plan = kaveon_optim::binder::bind(plan, &manager)
        .unwrap_or_else(|error| panic!("{statement} binding: {error}"));
    let plan = kaveon_optim::rules::push_filter_down(plan);
    let plan = kaveon_optim::rules::push_projection_down(plan);
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let local_batches = drain(local.operator.as_mut());
    drop(local);
    let distributed_batches = execute_distributed(statement, &plan, &manager, 3, &pool)
        .unwrap_or_else(|error| panic!("{statement} distributed: {error}"));

    for batches in [&local_batches, &distributed_batches] {
        assert_eq!(batches.len(), 1, "{statement}");
        let result = &batches[0];
        let list = result
            .column(0)
            .as_any()
            .downcast_ref::<arrow::array::ListArray>()
            .unwrap();
        assert_eq!(list.len(), 1, "{statement}");
        let items = list.value(0);
        let actual = match items.data_type() {
            DataType::Int32 => {
                let items = items.as_primitive::<arrow::datatypes::Int32Type>();
                (0..items.len())
                    .map(|index| (!items.is_null(index)).then(|| items.value(index)))
                    .collect::<Vec<_>>()
            }
            DataType::Int64 => {
                let items = items.as_primitive::<arrow::datatypes::Int64Type>();
                (0..items.len())
                    .map(|index| {
                        (!items.is_null(index)).then(|| {
                            i32::try_from(items.value(index)).expect("test values fit INTEGER")
                        })
                    })
                    .collect::<Vec<_>>()
            }
            other => panic!("unexpected ARRAY_AGG item type: {other}"),
        };
        assert_eq!(actual, expected, "{statement}");
        let expected_type = DataType::List(Arc::new(Field::new("item", DataType::Int32, true)));
        assert_eq!(
            result.schema().field(0).data_type(),
            &expected_type,
            "{statement}"
        );
    }
    assert_eq!(pool.snapshot().current_bytes, 0, "{statement}");
    let _ = std::fs::remove_dir_all(directory);
}

/// ARRAY_AGG's ordering-key ceiling is derived from its bounded state budget,
/// not the old arbitrary sixteen-key restriction. Mixed direction and NULL
/// placement survive local execution, partial-state serialization, and merge.
#[test]
fn distributed_array_agg_accepts_seventeen_mixed_order_keys() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-array-agg-seventeen-keys-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let pool = QueryMemoryPool::new("array-agg-seventeen-keys", 16 << 20).unwrap();
    let order_by = (1..=17)
        .map(|index| {
            let (direction, nulls) = match index {
                1 => ("ASC", "LAST"),
                2 => ("DESC", "FIRST"),
                17 => ("DESC", "LAST"),
                _ if index % 2 == 0 => ("DESC", "LAST"),
                _ => ("ASC", "FIRST"),
            };
            format!("k{index} {direction} NULLS {nulls}")
        })
        .collect::<Vec<_>>()
        .join(", ");
    let row = |value: i64, k1: &str, k2: &str, k17: i32| {
        format!(
            "(CAST({value} AS BIGINT), {k1}, {k2}, {}, {k17})",
            std::iter::repeat_n("0", 14).collect::<Vec<_>>().join(", ")
        )
    };
    let rows = [
        row(20, "1", "2", 0),
        row(10, "1", "1", 0),
        row(30, "CAST(NULL AS INTEGER)", "9", 0),
        row(40, "1", "CAST(NULL AS INTEGER)", 0),
        row(50, "1", "2", 1),
    ]
    .join(", ");
    let columns = (1..=17)
        .map(|index| format!("k{index}"))
        .collect::<Vec<_>>()
        .join(", ");
    let statement = format!(
        "SELECT ARRAY_AGG(v ORDER BY {order_by}) AS result FROM (VALUES {rows}) AS t(v, {columns})"
    );
    let plan = bound_plan(&statement, &manager);
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let local_batches = drain(local.operator.as_mut());
    drop(local);
    let distributed_batches = execute_distributed(&statement, &plan, &manager, 3, &pool)
        .unwrap_or_else(|error| panic!("{statement} distributed: {error}"));

    for batches in [&local_batches, &distributed_batches] {
        assert_eq!(batches.len(), 1, "{statement}");
        let result = &batches[0];
        let list = result
            .column(0)
            .as_any()
            .downcast_ref::<arrow::array::ListArray>()
            .expect("ARRAY_AGG returns a ListArray");
        let array_values = list.value(0);
        let values = array_values
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("ARRAY_AGG values are BIGINT");
        let actual = (0..values.len())
            .map(|index| values.value(index))
            .collect::<Vec<_>>();
        assert_eq!(actual, vec![40, 50, 20, 10, 30], "{statement}");
    }
    assert_eq!(pool.snapshot().current_bytes, 0, "{statement}");
    let _ = std::fs::remove_dir_all(directory);
}

/// Explicit INTEGER values isolate ARRAY_AGG's two-key ordering contract from
/// the parser's independent integer-literal type inference behavior.
#[test]
fn distributed_array_agg_cast_integer_orders_by_multiple_keys() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-array-agg-cast-multikey-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let pool = QueryMemoryPool::new("distributed-array-agg-cast-multikey", 16 << 20).unwrap();
    let statement = "SELECT ARRAY_AGG(CAST(x AS INTEGER) ORDER BY y ASC NULLS LAST, z DESC NULLS LAST) AS agg_result \
        FROM (VALUES (10, 2, 1), (20, 2, 3), (30, CAST(NULL AS INTEGER), 9), \
        (40, 1, CAST(NULL AS INTEGER)), (50, 2, CAST(NULL AS INTEGER))) AS t(x, y, z)";
    let expected = vec![Some(40), Some(20), Some(10), Some(50), Some(30)];
    let mut plan =
        kaveon_sql::logical_plan::trino_logical_plan(statement, &[], &HashMap::new(), false)
            .unwrap_or_else(|error| panic!("{statement} Trino lowering: {error}"));
    crate::planner::qualify_tables(&mut plan, "lake", "events");
    let plan = kaveon_optim::binder::bind(plan, &manager)
        .unwrap_or_else(|error| panic!("{statement} binding: {error}"));
    let plan = kaveon_optim::rules::push_filter_down(plan);
    let plan = kaveon_optim::rules::push_projection_down(plan);
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let local_batches = drain(local.operator.as_mut());
    drop(local);
    let distributed_batches = execute_distributed(statement, &plan, &manager, 3, &pool)
        .unwrap_or_else(|error| panic!("{statement} distributed: {error}"));

    for batches in [&local_batches, &distributed_batches] {
        assert_eq!(batches.len(), 1, "{statement}");
        let result = &batches[0];
        let expected_type = DataType::List(Arc::new(Field::new("item", DataType::Int32, true)));
        assert_eq!(
            result.schema().field(0).data_type(),
            &expected_type,
            "{statement}"
        );
        let list = result
            .column(0)
            .as_any()
            .downcast_ref::<arrow::array::ListArray>()
            .unwrap();
        let items = list.value(0);
        let items = items
            .as_any()
            .downcast_ref::<arrow::array::Int32Array>()
            .unwrap();
        let actual = (0..items.len())
            .map(|index| (!items.is_null(index)).then(|| items.value(index)))
            .collect::<Vec<_>>();
        assert_eq!(actual, expected, "{statement}");
    }
    assert_eq!(pool.snapshot().current_bytes, 0, "{statement}");
    let _ = std::fs::remove_dir_all(directory);
}

/// Fabric's T-SQL `ORDER BY ALL` sorts every projected key in select-list
/// order; NULL remains the lowest value in both directions. Exercise mixed
/// text/integer keys through both the local operator and three-worker path.
#[test]
fn distributed_tsql_order_by_all_orders_projection_keys_and_nulls() {
    let directory = std::env::temp_dir().join(format!("kaveon-order-all-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let pool = QueryMemoryPool::new("distributed-tsql-order-all", 16 << 20).unwrap();
    let rows = "(VALUES ('z', CAST(1 AS BIGINT)), ('a', CAST(NULL AS BIGINT)), ('a', CAST(3 AS BIGINT)), (CAST(NULL AS VARCHAR), CAST(0 AS BIGINT))) AS v(label, amount)";
    for (direction, expected) in [
        (
            "",
            vec!["NULL\u{1f}0", "a\u{1f}NULL", "a\u{1f}3", "z\u{1f}1"],
        ),
        (
            " DESC",
            vec!["z\u{1f}1", "a\u{1f}3", "a\u{1f}NULL", "NULL\u{1f}0"],
        ),
    ] {
        let statement = format!("SELECT label, amount FROM {rows} ORDER BY ALL{direction}");
        let plan = bound_plan(&statement, &manager);
        let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
            .unwrap_or_else(|error| panic!("{statement} local: {error}"));
        let local_rows = canonical_rows(&drain(local.operator.as_mut()), true);
        drop(local);
        let distributed_rows = canonical_rows(
            &execute_distributed(&statement, &plan, &manager, 3, &pool)
                .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
            true,
        );
        assert_eq!(local_rows, expected, "{statement}");
        assert_eq!(distributed_rows, expected, "{statement}");
        assert_eq!(pool.snapshot().current_bytes, 0);
    }
    let _ = std::fs::remove_dir_all(directory);
}

/// Fabric `GROUP BY ALL` groups by every simple non-aggregate projection;
/// include NULL and an alias to qualify grouping and output binding locally
/// and through the three-worker aggregation path.
#[test]
fn distributed_fabric_group_by_all_groups_projected_alias_with_nulls() {
    let directory = std::env::temp_dir().join(format!("kaveon-group-all-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let pool = QueryMemoryPool::new("distributed-fabric-group-all", 16 << 20).unwrap();
    let statement = "SELECT region AS area, COUNT(*) AS n FROM (VALUES ('west'), ('east'), ('west'), (CAST(NULL AS VARCHAR))) AS v(region) GROUP BY ALL ORDER BY area";
    let plan = bound_plan(statement, &manager);
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let local_rows = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let distributed_rows = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    let expected = vec!["east\u{1f}1", "west\u{1f}2", "NULL\u{1f}1"];
    assert_eq!(local_rows, expected);
    assert_eq!(distributed_rows, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// A typed NULL array contributes no values but still participates in Trino's
/// multi-array padding shape. The non-null sibling determines row count and
/// the NULL array column is null-padded for every output row.
#[test]
fn distributed_multi_array_unnest_typed_null_array_pads_rows() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-unnest-null-array-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT * FROM UNNEST(ARRAY[1, 2], CAST(NULL AS ARRAY<VARCHAR>)) WITH ORDINALITY AS t(id, label, ord) ORDER BY ord";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-unnest-null-array", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(actual, vec!["1\u{1f}NULL\u{1f}1", "2\u{1f}NULL\u{1f}2"]);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// A typed NULL array used as the only UNNEST input is an empty relation but
/// must still bind its element schema before producing zero rows.
#[test]
fn distributed_unnest_typed_null_array_is_empty_with_schema() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-unnest-null-array-empty-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT label FROM UNNEST(CAST(NULL AS ARRAY<VARCHAR>)) AS t(label)";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-unnest-null-array-empty", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    assert!(expected.is_empty());
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert!(actual.is_empty());
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// BigQuery's zero-based `WITH OFFSET` form shares the same leaf fragment
/// operator as Trino's one-based `WITH ORDINALITY`; the start value must
/// survive binding, serialization, and distributed execution.
#[test]
fn distributed_unnest_with_offset_is_zero_based() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-unnest-offset-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT * FROM UNNEST(ARRAY[10, 20]) WITH OFFSET AS off ORDER BY off";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-unnest-offset", 16 << 20).unwrap();
    let batches = execute_distributed(statement, &plan, &manager, 3, &pool)
        .unwrap_or_else(|error| panic!("{statement}: {error}"));
    assert_eq!(
        canonical_rows(&batches, true),
        vec!["10\u{1f}0", "20\u{1f}1"]
    );
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// `SEQUENCE` is a typed Trino array constructor, so the row-producing
/// function must survive the same distributed leaf-fragment path as a literal
/// ARRAY rather than being rejected as an arbitrary table function.
#[test]
fn distributed_sequence_unnest_matches_trino_rows() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-unnest-sequence-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement =
        "SELECT * FROM UNNEST(SEQUENCE(2, 6, 2)) WITH ORDINALITY AS t(value, ord) ORDER BY ord";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-unnest-sequence", 16 << 20).unwrap();
    let batches = execute_distributed(statement, &plan, &manager, 3, &pool)
        .unwrap_or_else(|error| panic!("{statement}: {error}"));
    assert_eq!(
        canonical_rows(&batches, true),
        vec!["2\u{1f}1", "4\u{1f}2", "6\u{1f}3"]
    );
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_checksum_matches_local_grouped_and_filtered_sums() {
    let directory = std::env::temp_dir().join(format!("kaveon-checksum-{}", uuid::Uuid::new_v4()));
    let manager = events_catalog(&directory);
    let pool = QueryMemoryPool::new("checksum", 32 << 20).unwrap();
    for sql in [
        "SELECT surface, COUNT(*) AS n, to_hex(checksum(user_id)) AS digest FROM events GROUP BY surface ORDER BY surface",
        "SELECT surface, to_hex(checksum(industry)) AS c, to_hex(checksum(user_id)) AS u FROM events GROUP BY surface ORDER BY surface",
        "SELECT to_hex(checksum(user_id) FILTER (WHERE industry IS NULL)) AS c FROM events",
        "SELECT to_hex(checksum(x)) AS c FROM (VALUES (1),(2),(NULL)) t(x)",
    ] {
        let plan = bound_plan(sql, &manager);
        let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool).unwrap();
        let expected = canonical_rows(&drain(local.operator.as_mut()), true);
        drop(local);
        let batches = execute_distributed(sql, &plan, &manager, 3, &pool)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
        assert!(!expected.is_empty());
        assert_eq!(canonical_rows(&batches, true), expected, "{sql}");
        if sql.contains("VALUES") {
            assert_eq!(expected, vec!["EA51BC7B38D908D5"]);
        }
        assert_eq!(pool.snapshot().current_bytes, 0);
    }
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_numeric_histogram_preserves_weights_and_real_keys() {
    use arrow::array::AsArray;
    use arrow::datatypes::Float32Type;
    let directory =
        std::env::temp_dir().join(format!("kaveon-numeric-histogram-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT numeric_histogram(2, CAST(x AS REAL), CAST(w AS DOUBLE)) AS h FROM (VALUES (1,1),(1,2),(2,3),(9,4),(NULL,8),(6,NULL)) AS t(x,w)";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-histogram", 16 << 20).unwrap();
    let batches = execute_distributed(statement, &plan, &manager, 3, &pool).unwrap();
    let result = batches
        .iter()
        .find(|b| b.num_rows() > 0)
        .unwrap()
        .column(0)
        .as_map();
    assert_eq!(
        result
            .keys()
            .as_primitive::<Float32Type>()
            .values()
            .as_ref(),
        &[1.5, 9.0]
    );
    assert_eq!(
        result
            .values()
            .as_primitive::<Float32Type>()
            .values()
            .as_ref(),
        &[6.0, 4.0]
    );
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_listagg_orders_before_concatenating() {
    let directory = std::env::temp_dir().join(format!("kaveon-listagg-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT listagg(v, '|' ON OVERFLOW TRUNCATE '...' WITH COUNT) WITHIN GROUP (ORDER BY n DESC, v) AS probe FROM (VALUES ('b',2),('a',2),('z',1),(NULL,3)) AS t(v,n)";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-listagg", 16 << 20).unwrap();
    let batches = execute_distributed(statement, &plan, &manager, 3, &pool).unwrap();
    assert_eq!(canonical_rows(&batches, true), vec!["a|b|z"]);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_sequence_table_preserves_multi_batch_range() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-table-sequence-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT count(*) AS n, sum(v) AS total FROM TABLE(sequence(start => 100000, stop => 1, step => -1)) AS s(v)";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-table-sequence", 16 << 20).unwrap();
    let batches = execute_distributed(statement, &plan, &manager, 3, &pool).unwrap();
    assert_eq!(
        canonical_rows(&batches, true),
        vec!["100000\u{1f}5000050000"]
    );
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// Trino infers a descending unit step when SEQUENCE starts above its stop.
#[test]
fn distributed_sequence_unnest_infers_descending_default_step() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-unnest-sequence-descending-default-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT value, ord FROM UNNEST(SEQUENCE(3, 1)) WITH ORDINALITY AS t(value, ord) ORDER BY ord";
    let plan = bound_plan(statement, &manager);
    let pool =
        QueryMemoryPool::new("distributed-unnest-sequence-descending-default", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(actual, vec!["3\u{1f}1", "2\u{1f}2", "1\u{1f}3"]);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// EXCEPT ALL removes only the matched multiplicity, including NULL values;
/// the distributed set path must preserve that three-valued key semantics.
#[test]
fn distributed_except_all_preserves_null_multiplicity() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-except-all-null-multiplicity-{}",
        uuid::Uuid::new_v4()
    ));
    let manager = events_catalog(&directory);
    let statement = "SELECT value FROM (VALUES (1), (1), (CAST(NULL AS BIGINT)), (CAST(NULL AS BIGINT)), (2)) AS left_values(value) EXCEPT ALL SELECT value FROM (VALUES (1), (CAST(NULL AS BIGINT)), (3)) AS right_values(value) ORDER BY value NULLS LAST";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-except-all-null-multiplicity", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(
        actual,
        vec!["1".to_owned(), "2".to_owned(), "NULL".to_owned()]
    );
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// Distinct aggregates must ignore NULL inputs consistently when partial
/// workers merge their states: COUNT is zero, while SUM and AVG remain NULL.
#[test]
fn distributed_distinct_aggregates_ignore_null_inputs() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-distinct-null-aggregates-{}",
        uuid::Uuid::new_v4()
    ));
    let manager = events_catalog(&directory);
    let statement = "SELECT COUNT(DISTINCT value) AS n, SUM(DISTINCT value) AS total, AVG(DISTINCT value) AS average FROM (VALUES (CAST(NULL AS BIGINT)), (CAST(NULL AS BIGINT))) AS input(value)";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-distinct-null-aggregates", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(actual, vec!["0\u{1f}NULL\u{1f}NULL".to_owned()]);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_array_function_unnest_matches_trino_rows() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-unnest-array-function-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement =
        "SELECT * FROM UNNEST(ARRAY_CONCAT(ARRAY[1, 2], ARRAY[3])) WITH OFFSET AS off ORDER BY off";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-unnest-array-function", 16 << 20).unwrap();
    let batches = execute_distributed(statement, &plan, &manager, 3, &pool)
        .unwrap_or_else(|error| panic!("{statement}: {error}"));
    assert_eq!(
        canonical_rows(&batches, true),
        vec!["1\u{1f}0", "2\u{1f}1", "3\u{1f}2"]
    );
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// Nested `ARRAY_REPEAT` must keep the inner `ARRAY<bigint>` boundaries when
/// the scalar expression is evaluated inside the distributed leaf fragment.
/// This catches the wire/planner path that local expression tests cannot see:
/// each output row is itself an Arrow list, rather than a flattened sequence
/// of integers.
#[test]
fn distributed_nested_array_repeat_preserves_inner_arrays() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-unnest-array-repeat-nested-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement =
        "SELECT value FROM UNNEST(ARRAY_REPEAT(ARRAY[1, 2], 2)) AS t(value) ORDER BY value";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-unnest-array-repeat-nested", 16 << 20).unwrap();
    let batches = execute_distributed(statement, &plan, &manager, 3, &pool)
        .unwrap_or_else(|error| panic!("{statement}: {error}"));
    assert_eq!(canonical_rows(&batches, true), vec!["[1, 2]", "[1, 2]"]);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// Trino's REPEAT overload accepts ARRAY values in addition to VARCHAR. Keep
/// this alias on the distributed path so it cannot regress to string-only
/// evaluation or flatten nested list boundaries.
#[test]
fn distributed_repeat_array_alias_preserves_inner_arrays() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-repeat-array-alias-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT value FROM UNNEST(REPEAT(ARRAY[1, 2], 2)) AS t(value) ORDER BY value";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-repeat-array-alias", 16 << 20).unwrap();
    let batches = execute_distributed(statement, &plan, &manager, 3, &pool)
        .unwrap_or_else(|error| panic!("{statement}: {error}"));
    assert_eq!(canonical_rows(&batches, true), vec!["[1, 2]", "[1, 2]"]);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// Narrow signed/unsigned integer join keys must widen only for hashing while
/// preserving NULL exclusion and extreme values through the distributed path.
#[test]
fn distributed_narrow_integer_join_keys_match_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-narrow-integer-join-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT l.k FROM (VALUES (CAST(0 AS SMALLINT)), (CAST(32767 AS SMALLINT)), (CAST(NULL AS SMALLINT))) l(k) JOIN (VALUES (CAST(32767 AS SMALLINT)), (CAST(-32768 AS SMALLINT)), (CAST(NULL AS SMALLINT))) r(k) USING (k) ORDER BY l.k";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-narrow-integer-join", 16 << 20).unwrap();
    let batches = execute_distributed(statement, &plan, &manager, 3, &pool)
        .unwrap_or_else(|error| panic!("{statement}: {error}"));
    assert_eq!(canonical_rows(&batches, true), vec!["32767"]);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// A bounded recursive CTE written with UNION (rather than UNION ALL) should
/// retain its recursive integer sequence through the distributed planner.
#[test]
fn distributed_recursive_cte_union_matches_trino_rows() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-recursive-cte-union-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "WITH RECURSIVE numbers(n) AS (SELECT 1 UNION SELECT n + 1 FROM numbers WHERE n < 5) SELECT n FROM numbers ORDER BY n";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-recursive-cte-union", 16 << 20).unwrap();
    let batches = execute_distributed(statement, &plan, &manager, 3, &pool)
        .unwrap_or_else(|error| panic!("{statement}: {error}"));
    assert_eq!(
        canonical_rows(&batches, true),
        vec!["1", "2", "3", "4", "5"]
    );
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// A bounded descending recursive CTE must preserve the UNION ALL recursion
/// direction and stop at its strict lower bound on every worker.
#[test]
fn distributed_recursive_cte_descending_union_all_matches_trino_rows() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-recursive-cte-descending-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "WITH RECURSIVE countdown(n) AS (SELECT 5 UNION ALL SELECT n - 1 FROM countdown WHERE n > 1) SELECT n FROM countdown ORDER BY n";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-recursive-cte-descending", 16 << 20).unwrap();
    let batches = execute_distributed(statement, &plan, &manager, 3, &pool)
        .unwrap_or_else(|error| panic!("{statement}: {error}"));
    assert_eq!(
        canonical_rows(&batches, true),
        vec!["1", "2", "3", "4", "5"]
    );
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_map_keys_unnest_matches_trino_rows() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-unnest-map-keys-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT * FROM UNNEST(MAP_KEYS(MAP(ARRAY['a', 'b'], ARRAY[1, 2]))) AS t(value) ORDER BY value";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-unnest-map-keys", 16 << 20).unwrap();
    let batches = execute_distributed(statement, &plan, &manager, 3, &pool)
        .unwrap_or_else(|error| panic!("{statement}: {error}"));
    assert_eq!(canonical_rows(&batches, true), vec!["a", "b"]);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// Missing map keys return false/NULL through the Trino-compatible lookup
/// functions without turning absence into an execution error.
#[test]
fn distributed_map_lookup_missing_key_matches_trino_rows() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-map-lookup-missing-key-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT MAP_CONTAINS_KEY(MAP(ARRAY['a', 'b'], ARRAY[10, 20]), 'missing') AS has_key, MAP_ELEMENT_AT(MAP(ARRAY['a', 'b'], ARRAY[10, 20]), 'missing') AS value FROM events LIMIT 1";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-map-lookup-missing-key", 16 << 20).unwrap();
    let batches = execute_distributed(statement, &plan, &manager, 3, &pool)
        .unwrap_or_else(|error| panic!("{statement}: {error}"));
    assert_eq!(canonical_rows(&batches, true), vec!["false\u{1f}NULL"]);
    assert_eq!(pool.snapshot().current_bytes, 0);

    // Trino's map subscript is strict when the map is non-null and the key is
    // absent; ELEMENT_AT/MAP_ELEMENT_AT retain NULL-on-missing semantics.
    let strict =
        "SELECT MAP(ARRAY['a', 'b'], ARRAY[10, 20])['missing'] AS value FROM events LIMIT 1";
    let strict_plan = bound_plan(strict, &manager);
    let local_error = crate::planner::plan_query_with_memory(&strict_plan, &manager, &pool)
        .unwrap()
        .operator
        .next_batch()
        .unwrap_err()
        .to_string();
    assert!(
        local_error.contains("Key not present in map: missing"),
        "{local_error}"
    );
    assert_eq!(pool.snapshot().current_bytes, 0);
    let distributed_error = execute_distributed(strict, &strict_plan, &manager, 3, &pool)
        .expect_err("map subscript must fail when the key is absent")
        .to_string();
    assert!(
        distributed_error.contains("Key not present in map: missing"),
        "{distributed_error}"
    );
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// Comparable ROW keys are valid Trino map keys. Lookup must use recursive
/// complex-value equality on every worker instead of the scalar-key fast path.
#[test]
fn distributed_map_lookup_row_key_matches_local_rows() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-map-row-key-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT MAP_CONTAINS_KEY(MAP(ARRAY[ROW(7, 'alpha')], ARRAY[99]), ROW(7, 'alpha')) AS has_key, MAP_ELEMENT_AT(MAP(ARRAY[ROW(7, 'alpha')], ARRAY[99]), ROW(7, 'alpha')) AS value FROM events LIMIT 1";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-map-row-key", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local planning: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(expected, vec!["true\u{1f}99"]);
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// Nested ARRAY values inside a MAP cast are a supported Trino complex-type
/// shape.  The recursive evaluator already preserves both list offset levels;
/// keep the parser fallback and the three-worker path on the same contract.
#[test]
fn distributed_nested_array_map_cast_matches_local_rows() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-map-nested-array-cast-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT ELEMENT_AT(ELEMENT_AT(ELEMENT_AT(CAST(MAP(ARRAY['numbers'], ARRAY[ARRAY[ARRAY[1, 2]]]) AS MAP(VARCHAR, ARRAY(ARRAY(BIGINT)))), 'numbers'), 1), 2) AS value FROM events LIMIT 1";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-map-nested-array-cast", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local planning: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(expected, vec!["2"]);
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// MAP_VALUES is a row-producing map projection and must retain value order
/// and values through the distributed UNNEST path, just like MAP_KEYS.
#[test]
fn distributed_map_values_unnest_matches_trino_rows() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-unnest-map-values-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT * FROM UNNEST(MAP_VALUES(MAP(ARRAY['a', 'b'], ARRAY[10, 20]))) AS t(value) ORDER BY value";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-unnest-map-values", 16 << 20).unwrap();
    let batches = execute_distributed(statement, &plan, &manager, 3, &pool)
        .unwrap_or_else(|error| panic!("{statement}: {error}"));
    assert_eq!(canonical_rows(&batches, true), vec!["10", "20"]);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// Correlated MAP_VALUES must be evaluated once per left row and preserve
/// one-based ordinality through the distributed lateral UNNEST path.
#[test]
fn distributed_correlated_map_values_unnest_with_ordinality() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-correlated-unnest-map-values-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT x.id, u.value, u.ord FROM (VALUES (1), (2)) AS x(id) CROSS JOIN LATERAL UNNEST(MAP_VALUES(MAP(ARRAY['first', 'second'], ARRAY[x.id, x.id + 10]))) WITH ORDINALITY AS u(value, ord) ORDER BY x.id, u.ord";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-correlated-unnest-map-values", 16 << 20).unwrap();
    let batches = execute_distributed(statement, &plan, &manager, 3, &pool)
        .unwrap_or_else(|error| panic!("{statement}: {error}"));
    assert_eq!(
        canonical_rows(&batches, true),
        vec![
            "1\u{1f}1\u{1f}1",
            "1\u{1f}11\u{1f}2",
            "2\u{1f}2\u{1f}1",
            "2\u{1f}12\u{1f}2"
        ]
    );
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_correlated_map_keys_unnest_with_ordinality() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-correlated-unnest-map-keys-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT x.id, u.key, u.ord FROM (VALUES (1), (3)) AS x(id) CROSS JOIN LATERAL UNNEST(MAP_KEYS(MAP(ARRAY[x.id, x.id + 10], ARRAY[100, 200]))) WITH ORDINALITY AS u(key, ord) ORDER BY x.id, u.ord";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-correlated-unnest-map-keys", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(
        actual,
        vec![
            "1\u{1f}1\u{1f}1",
            "1\u{1f}11\u{1f}2",
            "3\u{1f}3\u{1f}1",
            "3\u{1f}13\u{1f}2",
        ]
    );
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_correlated_map_entries_unnest_with_ordinality() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-correlated-unnest-map-entries-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT x.id, u.key, u.value, u.ord FROM (VALUES (1), (3)) AS x(id) CROSS JOIN LATERAL UNNEST(MAP_ENTRIES(MAP(ARRAY[x.id, x.id + 10], ARRAY[100, 200]))) WITH ORDINALITY AS u(key, value, ord) ORDER BY x.id, u.ord";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-correlated-unnest-map-entries", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(
        actual,
        vec![
            "1\u{1f}1\u{1f}100\u{1f}1",
            "1\u{1f}11\u{1f}200\u{1f}2",
            "3\u{1f}3\u{1f}100\u{1f}1",
            "3\u{1f}13\u{1f}200\u{1f}2",
        ]
    );
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_correlated_map_entries_unnest_zips_and_pads_array() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-correlated-unnest-map-entries-zip-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT x.id, u.key, u.value, u.extra, u.ord FROM (VALUES (1), (3)) AS x(id) CROSS JOIN LATERAL UNNEST(MAP_ENTRIES(MAP(ARRAY[x.id], ARRAY[x.id + 10])), ARRAY[x.id, x.id + 20]) WITH ORDINALITY AS u(key, value, extra, ord) ORDER BY x.id, u.ord";
    let plan = bound_plan(statement, &manager);
    let pool =
        QueryMemoryPool::new("distributed-correlated-unnest-map-entries-zip", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(
        actual,
        vec![
            "1\u{1f}1\u{1f}11\u{1f}1\u{1f}1",
            "1\u{1f}NULL\u{1f}NULL\u{1f}21\u{1f}2",
            "3\u{1f}3\u{1f}13\u{1f}3\u{1f}1",
            "3\u{1f}NULL\u{1f}NULL\u{1f}23\u{1f}2",
        ]
    );
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_nested_correlated_lateral_unnest_matches_local_rows() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-nested-correlated-lateral-unnest-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT x.id, a.value, b.nested FROM (VALUES (1), (3)) AS x(id) CROSS JOIN LATERAL UNNEST(ARRAY[x.id, x.id + 10]) AS a(value) CROSS JOIN LATERAL UNNEST(ARRAY[a.value, a.value + 100]) AS b(nested) ORDER BY x.id, a.value, b.nested";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-nested-correlated-lateral", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(
        actual,
        vec![
            "1\u{1f}1\u{1f}1",
            "1\u{1f}1\u{1f}101",
            "1\u{1f}11\u{1f}11",
            "1\u{1f}11\u{1f}111",
            "3\u{1f}3\u{1f}3",
            "3\u{1f}3\u{1f}103",
            "3\u{1f}13\u{1f}13",
            "3\u{1f}13\u{1f}113",
        ]
    );
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_nested_row_correlated_lateral_unnest_matches_local_rows() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-nested-row-correlated-lateral-unnest-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT x.id, a.base, b.nested FROM (VALUES (1), (3)) AS x(id) CROSS JOIN LATERAL UNNEST(ARRAY[ROW(x.id, x.id + 10)]) AS a(id, base) CROSS JOIN LATERAL UNNEST(ARRAY[a.base, a.base + 100]) AS b(nested) ORDER BY x.id, a.base, b.nested";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-nested-row-correlated-lateral", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(
        actual,
        vec![
            "1\u{1f}11\u{1f}11",
            "1\u{1f}11\u{1f}111",
            "3\u{1f}13\u{1f}13",
            "3\u{1f}13\u{1f}113",
        ]
    );
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_array_histogram_unnest_matches_trino_rows() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-unnest-array-histogram-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT key, value FROM UNNEST(ARRAY_HISTOGRAM(ARRAY[2, 1, 2])) AS t(key, value) ORDER BY key";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-unnest-array-histogram", 16 << 20).unwrap();
    let batches = execute_distributed(statement, &plan, &manager, 3, &pool)
        .unwrap_or_else(|error| panic!("{statement}: {error}"));
    assert_eq!(canonical_rows(&batches, true), vec!["1\u{1f}1", "2\u{1f}2"]);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_map_entries_unnest_supports_row_field_access() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-unnest-map-entries-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT key, value FROM UNNEST(MAP_ENTRIES(MAP(ARRAY['a', 'b'], ARRAY[1, 2]))) AS t(key, value) ORDER BY key";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-unnest-map-entries", 16 << 20).unwrap();
    let batches = execute_distributed(statement, &plan, &manager, 3, &pool)
        .unwrap_or_else(|error| panic!("{statement}: {error}"));
    assert_eq!(canonical_rows(&batches, true), vec!["a\u{1f}1", "b\u{1f}2"]);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_map_from_entries_rejects_duplicate_keys() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-map-from-entries-duplicate-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT MAP_FROM_ENTRIES(ARRAY[ROW('a', 1), ROW('a', 2)]) FROM events LIMIT 1";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-map-from-entries-duplicate", 16 << 20).unwrap();
    let error = execute_distributed(statement, &plan, &manager, 3, &pool).unwrap_err();
    assert!(
        error.to_string().contains("duplicate")
            || error.to_string().contains("Duplicate")
            || error.to_string().contains("MAP_FROM_ENTRIES"),
        "unexpected duplicate-key error: {error}"
    );
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_map_from_entries_rejects_null_keys() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-map-from-entries-null-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement =
        "SELECT MAP_FROM_ENTRIES(ARRAY[ROW(CAST(NULL AS VARCHAR), 1)]) FROM events LIMIT 1";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-map-from-entries-null", 16 << 20).unwrap();
    let error = execute_distributed(statement, &plan, &manager, 3, &pool).unwrap_err();
    assert!(
        error.to_string().contains("NULL")
            || error.to_string().contains("null")
            || error.to_string().contains("MAP_FROM_ENTRIES"),
        "unexpected null-key error: {error}"
    );
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_map_entries_unnest_preserves_ordinality() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-unnest-map-entries-ordinality-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT key, value, ord FROM UNNEST(MAP_ENTRIES(MAP(ARRAY['a', 'b'], ARRAY[1, 2]))) WITH ORDINALITY AS t(key, value, ord) ORDER BY ord";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-unnest-map-entries-ordinality", 16 << 20).unwrap();
    let batches = execute_distributed(statement, &plan, &manager, 3, &pool)
        .unwrap_or_else(|error| panic!("{statement}: {error}"));
    assert_eq!(
        canonical_rows(&batches, true),
        vec!["a\u{1f}1\u{1f}1", "b\u{1f}2\u{1f}2"]
    );
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_row_array_unnest_expands_struct_columns() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-unnest-row-array-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement =
        "SELECT id, label FROM UNNEST(ARRAY[ROW(1, 'a'), NULL]) AS t(id, label) ORDER BY id";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-unnest-row-array", 16 << 20).unwrap();
    let batches = execute_distributed(statement, &plan, &manager, 3, &pool)
        .unwrap_or_else(|error| panic!("{statement}: {error}"));
    assert_eq!(
        canonical_rows(&batches, true),
        vec!["1\u{1f}a", "NULL\u{1f}NULL"]
    );
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// JSON_ARRAY_LENGTH returns the array cardinality and NULL for valid
/// non-array JSON values.  Keep the object and JSON-null cases on the
/// distributed path so worker-side JSON parsing cannot silently diverge from
/// the scalar evaluator semantics.
#[test]
fn distributed_json_array_length_non_arrays_are_null() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-json-array-length-non-arrays-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT JSON_ARRAY_LENGTH(JSON_PARSE('[1, 2, 3]')) AS array_length, JSON_ARRAY_LENGTH(JSON_PARSE('{\"a\":1}')) AS object_length, JSON_ARRAY_LENGTH(JSON_PARSE('null')) AS json_null_length FROM events LIMIT 1";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-json-array-length-non-arrays", 16 << 20).unwrap();
    let batches = execute_distributed(statement, &plan, &manager, 3, &pool)
        .unwrap_or_else(|error| panic!("{statement}: {error}"));
    assert_eq!(
        canonical_rows(&batches, true),
        vec!["3\u{1f}NULL\u{1f}NULL"]
    );
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// JSON_ARRAY_CONTAINS must return false for a valid JSON object rather than
/// treating the object as a one-element array. Keep this on the distributed
/// path because the JSON parse and membership evaluator run on each worker.
#[test]
fn distributed_json_array_contains_non_array_is_false() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-json-array-contains-non-array-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT JSON_ARRAY_CONTAINS(JSON_PARSE('{\"value\":1}'), CAST(1 AS BIGINT)) AS object_result FROM events LIMIT 1";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-json-array-contains-non-array", 16 << 20).unwrap();
    let batches = execute_distributed(statement, &plan, &manager, 3, &pool)
        .unwrap_or_else(|error| panic!("{statement}: {error}"));
    assert_eq!(canonical_rows(&batches, true), vec!["false"]);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// Explicit JSON_EXISTS ON ERROR actions distinguish malformed documents
/// from a valid document whose requested path is absent on every worker.
#[test]
fn distributed_json_exists_error_actions_match_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-json-exists-error-actions-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT JSON_EXISTS('not-json', '$.missing' TRUE ON ERROR) AS true_error, JSON_EXISTS('not-json', '$.missing' UNKNOWN ON ERROR) AS unknown_error, JSON_EXISTS('{\"missing\":1}', '$.absent' TRUE ON ERROR) AS missing_path FROM events LIMIT 1";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-json-exists-error-actions", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(expected, vec!["true\u{1f}NULL\u{1f}false"]);
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// JSON_EXISTS must apply its ON ERROR action to malformed runtime paths,
/// while a valid missing member remains an ordinary FALSE result.
#[test]
fn distributed_json_exists_malformed_path_error_actions_match_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-json-exists-malformed-path-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT JSON_EXISTS('{\"present\":1}', '$.present[' TRUE ON ERROR) AS true_error, JSON_EXISTS('{\"present\":1}', '$.present[' UNKNOWN ON ERROR) AS unknown_error, JSON_EXISTS('{\"present\":1}', '$.missing' TRUE ON ERROR) AS missing_path FROM events LIMIT 1";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-json-exists-malformed-path", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(expected, vec!["true\u{1f}NULL\u{1f}false"]);
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// JSON_QUERY keeps array-range selection and typed JSON materialization
/// identical through local planning and the three-worker fragment path.
#[test]
fn distributed_json_query_array_range_returning_json_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-json-query-range-returning-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT JSON_QUERY(JSON_PARSE('{\"items\":[{\"id\":1},{\"id\":2},{\"id\":3}]}'), '$.items[1 to 2].id' RETURNING JSON) AS ids FROM (VALUES (1), (2), (3)) AS input(id) ORDER BY input.id";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-json-query-range-returning", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(actual, vec!["[2,3]", "[2,3]", "[2,3]"]);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// Literal DEFAULT actions on an empty JSON path must retain the same
/// row-wise value through local planning and distributed fragments.
#[test]
fn distributed_json_value_default_on_empty_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-json-value-default-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT JSON_VALUE(JSON_PARSE('{\"x\":7}'), '$.missing' ON EMPTY DEFAULT 'fallback') AS value FROM (VALUES (1), (2), (3)) AS input(id) ORDER BY input.id";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-json-value-default", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(actual, vec!["fallback", "fallback", "fallback"]);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// SQL Server's native JSON_VALUE/JSON_QUERY text forms must preserve scalar
/// versus container semantics through local planning and three-worker
/// execution. JSON_VALUE returns NULL for a non-scalar path, while JSON_QUERY
/// returns the canonical JSON container text.
#[test]
fn distributed_tsql_json_text_functions_match_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-tsql-json-text-functions-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT JSON_VALUE('{\"customer\":{\"id\":42},\"items\":[1,2]}', '$.customer.id') AS customer_id, JSON_VALUE('{\"customer\":{\"id\":42},\"items\":[1,2]}', '$.customer') AS scalar_object, JSON_QUERY('{\"customer\":{\"id\":42},\"items\":[1,2]}', '$.customer') AS customer, JSON_QUERY('{\"customer\":{\"id\":42},\"items\":[1,2]}', '$.items') AS items FROM (VALUES (1), (2), (3)) AS input(id) ORDER BY input.id";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-tsql-json-text-functions", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(
        expected,
        vec!["42\u{1f}NULL\u{1f}{\"id\":42}\u{1f}[1,2]"; 3]
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// The bounded SQL Server/Fabric PERCENTILE_CONT form must interpolate over
/// the complete partition, not the default current-row window frame, and must
/// produce the same values through local and three-worker execution.
#[test]
fn distributed_tsql_percentile_cont_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-tsql-percentile-cont-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT country, user_id, PERCENTILE_CONT(0.5) WITHIN GROUP (ORDER BY actions) OVER (PARTITION BY country) AS median_actions FROM events WHERE event_date = '2026-07-04' ORDER BY country, user_id";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-tsql-percentile-cont", 32 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert!(!actual.is_empty());
    assert!(actual.iter().all(|row| row.contains("\u{1f}")));
    assert_eq!(pool.snapshot().current_bytes, 0);

    let null_statement = "SELECT PERCENTILE_CONT(0.5) WITHIN GROUP (ORDER BY value) OVER () AS median_value FROM (VALUES (CAST(NULL AS BIGINT)), (CAST(NULL AS BIGINT))) AS input(value)";
    let null_plan = bound_plan(null_statement, &manager);
    let mut null_local = crate::planner::plan_query_with_memory(&null_plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{null_statement} local: {error}"));
    let null_expected = canonical_rows(&drain(null_local.operator.as_mut()), false);
    drop(null_local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let null_actual = canonical_rows(
        &execute_distributed(null_statement, &null_plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{null_statement} distributed: {error}")),
        false,
    );
    assert_eq!(null_expected, vec!["NULL"; 2]);
    assert_eq!(null_actual, null_expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_percentile_disc_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-tsql-percentile-disc-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT country, user_id, PERCENTILE_DISC(0.5) WITHIN GROUP (ORDER BY actions) OVER (PARTITION BY country) AS median_actions FROM events WHERE event_date = '2026-07-04' ORDER BY country, user_id";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-tsql-percentile-disc", 32 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert!(!actual.is_empty());
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// A literal SQL/JSON path that is syntactically malformed is rejected before
/// ON ERROR actions in both local and three-worker execution.
#[test]
fn distributed_json_value_malformed_literal_path_fails_before_actions() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-json-value-default-malformed-path-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT JSON_VALUE(JSON_PARSE('{\"customer\":{}}'), '$.customer.id[' ON EMPTY DEFAULT 'empty-default' ON ERROR DEFAULT 'error-default') AS malformed_path, JSON_VALUE(JSON_PARSE('{\"customer\":{}}'), '$.customer.id' ON EMPTY DEFAULT 'empty-default' ON ERROR DEFAULT 'error-default') AS missing_path FROM (VALUES (1), (2), (3)) AS input(id) ORDER BY input.id";
    let plan = bound_plan(statement, &manager);
    let pool =
        QueryMemoryPool::new("distributed-json-value-default-malformed-path", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let local_error = local
        .operator
        .next_batch()
        .expect_err("a malformed literal JSON path is a syntax error before ON ERROR");
    drop(local);
    assert!(
        matches!(
            local_error,
            kaveon_core::KaveonError::JsonPathSyntaxError(_)
        ),
        "unexpected local path error: {local_error}"
    );
    let distributed_error = execute_distributed(statement, &plan, &manager, 3, &pool)
        .expect_err("distributed execution must reject the malformed literal path");
    assert!(
        distributed_error
            .to_string()
            .contains("invalid JSON path at row 0"),
        "unexpected distributed path error: {distributed_error}"
    );
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// A typed JSON scalar string must use the same VARCHAR coercion on the local
/// evaluator and every worker fragment. This closes the prepared JSON
/// RETURNING VARCHAR boundary without relying on a runtime row from storage.
#[test]
fn distributed_json_value_returning_varchar_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-json-value-returning-varchar-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT JSON_VALUE(JSON_PARSE('{\"label\":\"ready\"}'), '$.label' RETURNING VARCHAR) AS label FROM (VALUES (1), (2), (3)) AS input(id) ORDER BY input.id";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-json-value-returning-varchar", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(actual, vec!["ready", "ready", "ready"]);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// Typed JSON boolean extraction must preserve true/false values and JSON null
/// across the local evaluator and three-worker execution.
#[test]
fn distributed_json_value_returning_boolean_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-json-value-returning-boolean-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT JSON_VALUE(JSON_PARSE('{\"enabled\":true}'), '$.enabled' RETURNING BOOLEAN) AS enabled, JSON_VALUE(JSON_PARSE('{\"enabled\":false}'), '$.enabled' RETURNING BOOLEAN) AS disabled, JSON_VALUE(JSON_PARSE('{\"enabled\":null}'), '$.enabled' RETURNING BOOLEAN) AS missing FROM (VALUES (1), (2), (3)) AS input(id) ORDER BY input.id";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-json-value-returning-boolean", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(actual, vec!["true\u{1f}false\u{1f}NULL"; 3]);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// Typed JSON floating-point extraction must preserve fractional values and
/// JSON null through local and three-worker execution.
#[test]
fn distributed_json_value_returning_double_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-json-value-returning-double-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT JSON_VALUE(JSON_PARSE('{\"amount\":12.34}'), '$.amount' RETURNING DOUBLE) AS amount, JSON_VALUE(JSON_PARSE('{\"amount\":null}'), '$.amount' RETURNING DOUBLE) AS missing FROM (VALUES (1), (2), (3)) AS input(id) ORDER BY input.id";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-json-value-returning-double", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(actual, vec!["12.34\u{1f}NULL"; 3]);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// Trino REAL is single precision, so JSON_VALUE RETURNING REAL must round at
/// the Float32 boundary while preserving JSON null. Verify that type and
/// coercion semantics are identical in local and three-worker execution.
#[test]
fn distributed_json_value_returning_real_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-json-value-returning-real-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT JSON_VALUE(JSON_PARSE('{\"amount\":1.23456789}'), '$.amount' RETURNING REAL) AS amount, JSON_VALUE(JSON_PARSE('{\"amount\":null}'), '$.amount' RETURNING REAL) AS missing FROM (VALUES (1), (2), (3)) AS input(id) ORDER BY input.id";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-json-value-returning-real", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(actual, vec!["1.2345679\u{1f}NULL"; 3]);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// A partitioned value window with IGNORE NULLS must skip null predecessors
/// identically in local execution and in the three-worker fragment path.
#[test]
fn distributed_partitioned_lag_ignore_nulls_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-partitioned-lag-ignore-nulls-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT country, user_id, actions, LAG(industry) IGNORE NULLS OVER (PARTITION BY country ORDER BY actions, industry NULLS LAST, user_id) AS previous_industry FROM events WHERE event_date = '2026-07-04' ORDER BY country, actions, industry NULLS LAST, user_id LIMIT 12";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-partitioned-lag-ignore-nulls", 32 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(actual.len(), 12);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// Partitioned LAG/LEAD must preserve literal defaults and NULL treatment
/// after the hash exchange.  The explicit ROWS frame is accepted as part of
/// the window specification; offset functions retain their Trino positional
/// semantics while remaining partition-local.
#[test]
fn distributed_partitioned_lag_lead_defaults_match_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-partitioned-lag-lead-defaults-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT country, region, user_id, actions, LAG(industry, 2, 'missing') OVER (PARTITION BY region ORDER BY actions, industry NULLS LAST, user_id ROWS BETWEEN 2 PRECEDING AND CURRENT ROW) AS previous_industry, LEAD(industry, 2, 'missing') IGNORE NULLS OVER (PARTITION BY region ORDER BY actions, industry NULLS LAST, user_id ROWS BETWEEN CURRENT ROW AND 2 FOLLOWING) AS next_industry FROM events WHERE event_date = '2026-07-04' ORDER BY region, actions, industry NULLS LAST, user_id LIMIT 18";
    let plan = bound_plan(statement, &manager);
    let pool =
        QueryMemoryPool::new("distributed-partitioned-lag-lead-defaults", 256 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(actual.len(), 18);
    assert!(actual.iter().any(|row| row.contains("missing")));
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// Partitioned value windows must keep their frame-local value semantics after
/// the hash exchange.  Exercise all three Trino value-window functions with
/// explicit ROWS frames, NULLS ordering, and IGNORE NULLS; the global
/// unpartitioned exchange remains a separate qualification boundary.
#[test]
fn distributed_partitioned_value_windows_ignore_nulls_match_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-partitioned-value-windows-ignore-nulls-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT country, region, user_id, actions, FIRST_VALUE(industry) IGNORE NULLS OVER (PARTITION BY region ORDER BY actions, user_id ROWS BETWEEN 2 PRECEDING AND CURRENT ROW) AS first_industry, LAST_VALUE(industry) IGNORE NULLS OVER (PARTITION BY region ORDER BY actions, user_id ROWS BETWEEN 2 PRECEDING AND CURRENT ROW) AS last_industry, NTH_VALUE(industry, 2) IGNORE NULLS OVER (PARTITION BY region ORDER BY actions, user_id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) AS second_industry FROM events WHERE event_date = '2026-07-04' ORDER BY region, actions, user_id LIMIT 18";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-partitioned-value-windows", 256 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(actual.len(), 18);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// SQL binding casts NTH_VALUE's ordinal to the function's Int32 signature.
/// Exercise the bound SQL expressions (not hand-built Expr nodes) through both
/// the local and distributed server planners, including empty and peer frames.
#[test]
fn sql_value_windows_ignore_nulls_accept_bound_integer_ordinal() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-sql-value-windows-ignore-nulls-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let pool = QueryMemoryPool::new("sql-value-windows-ignore-nulls", 64 << 20).unwrap();

    let cases = [
        (
            "SELECT id, FIRST_VALUE(x) IGNORE NULLS OVER (ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS first_x, LAST_VALUE(x) IGNORE NULLS OVER (ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS last_x, NTH_VALUE(x, 2) IGNORE NULLS OVER (ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS second_x FROM (VALUES (1, CAST(NULL AS BIGINT)), (2, CAST(NULL AS BIGINT))) AS t(id, x) ORDER BY id",
            vec![
                "1\u{1f}NULL\u{1f}NULL\u{1f}NULL",
                "2\u{1f}NULL\u{1f}NULL\u{1f}NULL",
            ],
        ),
        (
            "SELECT id, x, FIRST_VALUE(x) IGNORE NULLS OVER (ORDER BY id RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS first_x, LAST_VALUE(x) IGNORE NULLS OVER (ORDER BY id RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS last_x, NTH_VALUE(x, 2) IGNORE NULLS OVER (ORDER BY id RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS second_x FROM (VALUES (1, CAST(NULL AS BIGINT)), (1, CAST(10 AS BIGINT)), (2, CAST(NULL AS BIGINT)), (2, CAST(20 AS BIGINT))) AS t(id, x) ORDER BY id, x NULLS FIRST",
            vec![
                "1\u{1f}NULL\u{1f}10\u{1f}10\u{1f}NULL",
                "1\u{1f}10\u{1f}10\u{1f}10\u{1f}NULL",
                "2\u{1f}NULL\u{1f}10\u{1f}20\u{1f}20",
                "2\u{1f}20\u{1f}10\u{1f}20\u{1f}20",
            ],
        ),
    ];

    for (statement, expected) in cases {
        let plan = bound_plan(statement, &manager);
        let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
            .unwrap_or_else(|error| panic!("{statement} local: {error}"));
        let local_rows = canonical_rows(&drain(local.operator.as_mut()), true);
        drop(local);
        assert_eq!(pool.snapshot().current_bytes, 0);
        assert_eq!(local_rows, expected, "local SQL result: {statement}");

        let distributed = execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}"));
        let distributed_rows = canonical_rows(&distributed, true);
        assert_eq!(
            distributed_rows, expected,
            "distributed SQL result: {statement}"
        );
        assert_eq!(pool.snapshot().current_bytes, 0);
    }

    let _ = std::fs::remove_dir_all(directory);
}

/// A NULL in a NOT IN subquery makes every non-matching probe UNKNOWN. Keep
/// this three-valued rule identical through the local planner and fragments,
/// including a NULL probe row.
#[test]
fn distributed_not_in_null_subquery_matches_trino_three_valued_semantics() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-not-in-null-subquery-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT x.id FROM (VALUES (1), (2), (NULL)) AS x(id) WHERE x.id NOT IN (SELECT y.id FROM (VALUES (2), (NULL)) AS y(id)) ORDER BY x.id";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-not-in-null-subquery", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert!(actual.is_empty(), "NULL subquery member must block NOT IN");
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// ROW subscripts are one-based and preserve a NULL parent row as NULL for
/// every selected field.  Run the same typed struct column through the local
/// planner and the three-worker fragment path so a worker-side struct/null
/// handling regression cannot hide behind the scalar evaluator tests.
#[test]
fn distributed_row_subscript_matches_local_and_rejects_invalid_constant_index() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-row-subscript-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();

    let record = StructArray::new(
        vec![
            Field::new("field0", DataType::Int64, true),
            Field::new("field1", DataType::Utf8, true),
            Field::new(
                "nested",
                DataType::Struct(vec![Field::new("value", DataType::Int64, true)].into()),
                true,
            ),
        ]
        .into(),
        vec![
            Arc::new(Int64Array::from(vec![Some(7), Some(9), Some(11)])) as ArrayRef,
            Arc::new(StringArray::from(vec![Some("a"), Some("b"), Some("c")])) as ArrayRef,
            Arc::new(StructArray::new(
                vec![Field::new("value", DataType::Int64, true)].into(),
                vec![Arc::new(Int64Array::from(vec![Some(21), Some(22), Some(23)])) as ArrayRef],
                Some(arrow::buffer::NullBuffer::from(vec![true, true, false])),
            )) as ArrayRef,
        ],
        Some(arrow::buffer::NullBuffer::from(vec![true, false, true])),
    );
    let batch = RecordBatch::try_new(
        Arc::new(Schema::new(vec![Field::new(
            "record",
            record.data_type().clone(),
            true,
        )])),
        vec![Arc::new(record)],
    )
    .unwrap();
    let mut catalog = MemoryCatalog::new(
        "lake",
        StorageType::Local {
            base_path: PathBuf::from(&directory),
        },
    )
    .with_schema("events");
    catalog
        .register_table("events", write(&directory, "events.parquet", &batch))
        .unwrap();
    let mut manager = CatalogManager::new("lake", "events");
    manager.register_catalog(Box::new(catalog));

    let statement = "SELECT record[1] AS first, record[2] AS second, ROW_FIELD(record, 'field0') AS named_first, ROW_FIELD(record, 'field1') AS named_second, ROW_FIELD(record, 'FIELD0') AS case_named_first, ROW_FIELD(ROW_FIELD(record, 'nested'), 'value') AS nested_value FROM events";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-row-subscript", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let mut local_batches = Vec::new();
    while let Some(batch) = local
        .operator
        .next_batch()
        .unwrap_or_else(|error| panic!("{statement} local execution: {error}"))
    {
        local_batches.push(batch);
    }
    let expected = canonical_rows(&local_batches, false);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(
        actual,
        vec![
            "11\u{1f}c\u{1f}11\u{1f}c\u{1f}11\u{1f}NULL",
            "7\u{1f}a\u{1f}7\u{1f}a\u{1f}7\u{1f}21",
            "NULL\u{1f}NULL\u{1f}NULL\u{1f}NULL\u{1f}NULL\u{1f}NULL",
        ]
    );
    assert_eq!(pool.snapshot().current_bytes, 0);

    let invalid = "SELECT record[4] FROM events";
    let invalid_plan = bound_plan(invalid, &manager);
    let error = execute_distributed(invalid, &invalid_plan, &manager, 3, &pool)
        .expect_err("an out-of-range constant ROW index must fail closed")
        .to_string();
    assert!(
        error.contains("ROW subscript index 4 is out of bounds"),
        "{error}"
    );
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// The Trino spelling uses a function table factor for a constant lateral
/// UNNEST. It must reach the same distributed leaf operator and preserve the
/// left relation's row for each unnested value.
#[test]
fn distributed_constant_lateral_unnest_matches_trino_shape() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-lateral-unnest-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT x.id, u.value FROM (VALUES (1)) AS x(id) CROSS JOIN LATERAL UNNEST(ARRAY[10, 20]) AS u(value) ORDER BY u.value";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-lateral-unnest", 16 << 20).unwrap();
    let batches = execute_distributed(statement, &plan, &manager, 3, &pool)
        .unwrap_or_else(|error| panic!("{statement}: {error}"));
    assert_eq!(
        canonical_rows(&batches, true),
        vec!["1\u{1f}10", "1\u{1f}20"]
    );
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// SQL Server OUTER APPLY over an uncorrelated derived relation is equivalent
/// to a LEFT JOIN LATERAL. An empty derived result must preserve each outer
/// row with NULL-extended columns on both local and distributed paths.
#[test]
fn distributed_bounded_outer_apply_preserves_empty_outer_rows() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-outer-apply-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT e.user_id, a.next_id FROM events AS e OUTER APPLY (SELECT 99 AS next_id WHERE false) AS a ORDER BY e.user_id LIMIT 5";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-outer-apply", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local planning: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    assert_eq!(expected.len(), 5);
    assert!(expected.iter().all(|row| row.ends_with("\u{1f}NULL")));
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// `NOT IN` is null-aware: a NULL anywhere in the subquery makes every
/// non-matching comparison UNKNOWN. The right side is broadcast so this
/// remains true when the subquery is split across three workers.
#[test]
fn distributed_not_in_null_subquery_matches_local_semantics() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-not-in-null-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT id FROM (VALUES (1), (2), (3)) AS l(id) WHERE id NOT IN (SELECT value FROM (VALUES (2), (CAST(NULL AS BIGINT))) AS r(value)) ORDER BY id";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-not-in-null", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local planning: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    assert!(
        expected.is_empty(),
        "Trino NOT IN NULL semantics: {expected:?}"
    );
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);

    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert!(
        actual.is_empty(),
        "distributed NOT IN leaked rows: {actual:?}"
    );
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_correlated_not_in_null_residual_matches_local_semantics() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-correlated-not-in-null-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT l.id FROM (VALUES (1), (2), (3)) AS l(id) WHERE l.id NOT IN (SELECT r.value FROM (VALUES (1, true), (CAST(NULL AS BIGINT), true), (2, false)) AS r(value, keep) WHERE r.value = l.id AND r.keep) ORDER BY l.id";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-correlated-not-in-null", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local planning: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(expected, vec!["2", "3"]);
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_correlated_not_in_residual_matches_local_semantics() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-correlated-not-in-residual-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT l.id FROM (VALUES (1), (2), (3)) AS l(id) WHERE l.id NOT IN (SELECT r.value FROM (VALUES (1, 1), (1, 2), (2, 1), (CAST(NULL AS BIGINT), 9)) AS r(value, score) WHERE r.value = l.id AND r.score > l.id) ORDER BY l.id";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-correlated-not-in-residual", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local planning: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(expected, vec!["2", "3"]);
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_correlated_in_residual_matches_local_semantics() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-correlated-in-residual-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT l.id FROM (VALUES (1), (2), (3)) AS l(id) WHERE l.id IN (SELECT r.value FROM (VALUES (1, 1), (1, 2), (2, 1), (CAST(NULL AS BIGINT), 9)) AS r(value, score) WHERE r.value = l.id AND r.score > l.id) ORDER BY l.id";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-correlated-in-residual", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local planning: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(expected, vec!["1"]);
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_cte_reuse_self_join_matches_local_semantics() {
    let directory = std::env::temp_dir().join(format!("kaveon-cte-reuse-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "WITH base(id, label) AS (VALUES (1, 'a'), (2, 'b'), (3, 'c')) SELECT l.id, r.label FROM base l JOIN base r ON l.id = r.id WHERE l.id > 1 ORDER BY l.id";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-cte-reuse", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local planning: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(expected, vec!["2\u{1f}b", "3\u{1f}c"]);
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_cte_scope_survives_subquery_membership() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-cte-subquery-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "WITH base(id, label) AS (VALUES (1, 'a'), (2, 'b'), (3, 'c')) SELECT outer_base.id FROM base outer_base WHERE outer_base.id IN (SELECT inner_base.id FROM base inner_base WHERE inner_base.id > 1) ORDER BY outer_base.id";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-cte-subquery", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local planning: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(expected, vec!["2", "3"]);
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_chained_cte_join_matches_local_semantics() {
    let directory = std::env::temp_dir().join(format!("kaveon-cte-chain-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "WITH base(id, label) AS (VALUES (1, 'a'), (2, 'b'), (3, 'c')), filtered(id) AS (SELECT id FROM base WHERE id > 1) SELECT f.id, b.label FROM filtered f JOIN base b ON f.id = b.id ORDER BY f.id";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-cte-chain", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local planning: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(expected, vec!["2\u{1f}b", "3\u{1f}c"]);
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_nested_cte_scope_matches_local_semantics() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-nested-cte-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "WITH outer_rows(id, label) AS (WITH inner_rows(id, label) AS (VALUES (1, 'a'), (2, 'b'), (3, 'c')) SELECT id, label FROM inner_rows WHERE id > 1) SELECT id, label FROM outer_rows ORDER BY id";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-nested-cte", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local planning: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(expected, vec!["2\u{1f}b", "3\u{1f}c"]);
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_nested_cte_shadowing_matches_local_semantics() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-nested-cte-shadow-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "WITH rows AS (WITH rows AS (VALUES (1), (2)) SELECT column1 FROM rows) SELECT column1 FROM rows ORDER BY column1";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-nested-cte-shadow", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local planning: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(expected, vec!["1", "2"]);
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_nested_array_unnest_preserves_inner_lists() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-nested-array-unnest-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT CARDINALITY(u.value) AS element_count FROM UNNEST(ARRAY[ARRAY[1, 2], ARRAY[3]]) AS u(value) ORDER BY element_count";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-nested-array-unnest", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local planning: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(expected, vec!["1", "2"]);
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_nested_map_subscript_matches_local_semantics() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-nested-map-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT MAP(ARRAY['a', 'b'], ARRAY[MAP(ARRAY['x'], ARRAY[7]), MAP(ARRAY['x'], ARRAY[8])])['b']['x'] AS value FROM events LIMIT 1";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-nested-map", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local planning: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(expected, vec!["8"]);
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_array_mixed_integer_widths_promote_to_bigint() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-array-mixed-integer-widths-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT ELEMENT_AT(ARRAY[CAST(1 AS INTEGER), CAST(2 AS BIGINT)], 2) AS value FROM events LIMIT 1";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-array-mixed-integer-widths", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local planning: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(expected, vec!["2"]);
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_array_integer_and_double_promote_to_double() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-array-integer-double-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT ELEMENT_AT(ARRAY[CAST(1 AS INTEGER), CAST(2.5 AS DOUBLE)], 2) AS value FROM events LIMIT 1";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-array-integer-double", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local planning: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(expected, vec!["2.5"]);
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_array_integer_and_real_promote_to_double() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-array-integer-real-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT ELEMENT_AT(ARRAY[CAST(1 AS INTEGER), CAST(2.5 AS REAL)], 2) AS value FROM events LIMIT 1";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-array-integer-real", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local planning: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(expected, vec!["2.5"]);
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_array_uint32_and_bigint_promote_to_bigint() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-array-uint32-bigint-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT ELEMENT_AT(ARRAY[CAST(1 AS UINT32), CAST(2 AS BIGINT)], 2) AS value FROM events LIMIT 1";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-array-uint32-bigint", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local planning: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(expected, vec!["2"]);
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_array_decimal_and_real_promote_to_double() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-array-decimal-real-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT ELEMENT_AT(ARRAY[CAST(1.25 AS DECIMAL(10, 2)), CAST(2.5 AS REAL)], 2) AS value FROM events LIMIT 1";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-array-decimal-real", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local planning: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(expected, vec!["2.5"]);
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_array_decimal_and_double_promote_to_double() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-array-decimal-double-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT ELEMENT_AT(ARRAY[CAST(1.25 AS DECIMAL(10, 2)), CAST(2.5 AS DOUBLE)], 2) AS value FROM events LIMIT 1";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-array-decimal-double", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local planning: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(expected, vec!["2.5"]);
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_array_uint64_outside_bigint_range_fails_closed() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-array-uint64-overflow-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT ARRAY[CAST(18446744073709551615 AS UINT64), CAST(2 AS BIGINT)] AS values FROM events LIMIT 1";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-array-uint64-overflow", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool).unwrap();
    let local_error = local
        .operator
        .next_batch()
        .expect_err("implicit UINT64-to-BIGINT array narrowing must fail closed");
    drop(local);
    let distributed_error = execute_distributed(statement, &plan, &manager, 3, &pool)
        .expect_err("distributed overflow query must fail closed");
    assert!(
        local_error
            .to_string()
            .contains("UINT64 value is outside BIGINT range"),
        "unexpected local error: {local_error}"
    );
    assert!(
        distributed_error
            .to_string()
            .contains("UINT64 value is outside BIGINT range"),
        "unexpected distributed error: {distributed_error}"
    );
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_map_row_value_dereference_matches_local_schema() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-map-row-dereference-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT ROW_FIELD(MAP_ELEMENT_AT(MAP(ARRAY['a'], ARRAY[ROW(7, 'ok')]), 'a'), 'FIELD0') AS value FROM events LIMIT 1";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-map-row-dereference", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local planning: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(expected, vec!["7"]);
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_typed_json_default_matches_local_semantics() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-json-typed-default-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT JSON_VALUE(JSON_PARSE('{}'), '$.missing' RETURNING BIGINT ON EMPTY DEFAULT '7' ON ERROR DEFAULT '9') AS missing_value, JSON_VALUE('not-json', '$.value' RETURNING BIGINT ON EMPTY DEFAULT '7' ON ERROR DEFAULT '9') AS malformed_value FROM events LIMIT 1";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-json-typed-default", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local planning: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(expected, vec!["7\u{1f}9"]);
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_typed_json_query_default_matches_local_semantics() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-json-query-default-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT JSON_QUERY(JSON_PARSE('{}'), '$.missing' RETURNING JSON ON EMPTY DEFAULT '{\"fallback\":1}') AS fallback_value FROM events LIMIT 1";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-json-query-default", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local planning: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(expected, vec![r#"{"fallback":1}"#]);
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_json_path_mode_prefixes_match_local_semantics() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-json-path-mode-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT JSON_VALUE(JSON_PARSE('{\"x\":7}'), 'lax $.x') AS lax_value, JSON_QUERY(JSON_PARSE('{\"items\":[1,2]}'), 'strict $.items') AS strict_items FROM events LIMIT 1";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-json-path-mode", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local planning: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(expected, vec![r#"7[1,2]"#]);
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_typed_json_query_error_default_matches_local_semantics() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-json-query-error-default-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT JSON_QUERY('not-json', '$.missing' RETURNING JSON ON ERROR DEFAULT '{\"fallback\":2}') AS fallback_value FROM events LIMIT 1";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-json-query-error-default", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local planning: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(expected, vec![r#"{"fallback":2}"#]);
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_json_path_surrogate_pairs_match_local_semantics() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-json-path-surrogate-pairs-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = r#"SELECT JSON_VALUE(JSON_PARSE('{"\ud83d\ude00":{"value":17}}'), '$."\uD83D\uDE00".value' RETURNING BIGINT) AS dot_value, JSON_QUERY(JSON_PARSE('{"\ud83d\ude00":{"value":17}}'), '$["\ud83d\ude00"]') AS bracket_value, JSON_VALUE(JSON_PARSE('{"\ud83d\ude00":17}'), '$."\uD83D\u0041"') IS NULL AS malformed_pair FROM events LIMIT 1"#;
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-json-path-surrogate-pairs", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local planning: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(expected, vec!["17\u{1f}{\"value\":17}\u{1f}true"]);
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_json_path_mode_whitespace_matches_local_semantics() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-json-path-whitespace-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT JSON_VALUE(JSON_PARSE('{\"x\":7}'), 'lax   $.x') AS lax_value, JSON_QUERY(JSON_PARSE('{\"items\":[1,2]}'), 'strict\t$.items') AS strict_items FROM events LIMIT 1";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-json-path-whitespace", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local planning: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(expected, vec![r#"7[1,2]"#]);
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_json_value_date_returning_matches_local_semantics() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-json-date-returning-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT JSON_VALUE(JSON_PARSE('{\"day\":\"2024-01-02\"}'), '$.day' RETURNING DATE) AS day_value FROM events LIMIT 1";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-json-date-returning", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local planning: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(expected, vec!["2024-01-02"]);
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_json_value_timestamp_returning_matches_local_semantics() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-json-timestamp-returning-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT JSON_VALUE(JSON_PARSE('{\"created\":\"2024-01-02 03:04:05\"}'), '$.created' RETURNING TIMESTAMP) AS created_value FROM events LIMIT 1";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-json-timestamp-returning", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local planning: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(expected, vec!["2024-01-02T03:04:05"]);
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_json_value_timestamp_with_timezone_returning_matches_local_semantics() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-json-timestamp-tz-returning-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT JSON_VALUE(JSON_PARSE('{\"created\":\"2024-01-02 03:04:05+02:00\"}'), '$.created' RETURNING TIMESTAMP WITH TIME ZONE) AS created_value FROM events LIMIT 1";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-json-timestamp-tz-returning", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local planning: {error}"));
    let expected_batches = drain(local.operator.as_mut());
    drop(local);
    let actual_batches = execute_distributed(statement, &plan, &manager, 3, &pool)
        .unwrap_or_else(|error| panic!("{statement} distributed: {error}"));
    let expected = expected_batches[0]
        .column(0)
        .as_any()
        .downcast_ref::<TimestampMicrosecondArray>()
        .expect("local JSON_VALUE timestamp-with-time-zone result");
    let actual = actual_batches[0]
        .column(0)
        .as_any()
        .downcast_ref::<TimestampMicrosecondArray>()
        .expect("distributed JSON_VALUE timestamp-with-time-zone result");
    assert_eq!(expected.data_type(), actual.data_type());
    assert_eq!(expected.value(0), 1_704_157_445_000_000);
    assert_eq!(actual.value(0), expected.value(0));
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_correlated_sequence_unnest_repeats_each_left_row() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-correlated-sequence-unnest-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT x.stop, u.value FROM (VALUES (1), (3)) AS x(stop) CROSS JOIN LATERAL UNNEST(SEQUENCE(1, x.stop)) AS u(value) ORDER BY x.stop, u.value";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-correlated-sequence", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(actual, vec!["1\u{1f}1", "3\u{1f}1", "3\u{1f}2", "3\u{1f}3"]);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_correlated_array_function_unnest_repeats_each_left_row() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-correlated-array-function-unnest-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT x.id, u.value FROM (VALUES (1), (3)) AS x(id) CROSS JOIN LATERAL UNNEST(ARRAY_CONCAT(ARRAY[x.id], ARRAY[10])) AS u(value) ORDER BY x.id, u.value";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-correlated-array-function", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(
        actual,
        vec!["1\u{1f}1", "1\u{1f}10", "3\u{1f}3", "3\u{1f}10"]
    );
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// Correlated ARRAY_REPEAT must be evaluated per outer row before UNNEST, so
/// each left row receives its own repeat count.
#[test]
fn distributed_correlated_array_repeat_unnest_uses_outer_count() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-correlated-unnest-array-repeat-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT x.id, u.value FROM (VALUES (1), (3)) AS x(id) CROSS JOIN LATERAL UNNEST(ARRAY_REPEAT(x.id, x.id)) AS u(value) ORDER BY x.id, u.value";
    let plan = bound_plan(statement, &manager);
    let pool =
        QueryMemoryPool::new("distributed-correlated-unnest-array-repeat", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(actual, vec!["1\u{1f}1", "3\u{1f}3", "3\u{1f}3", "3\u{1f}3"]);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// Recursive typed array casts must preserve a nested list schema even when
/// the outer array is NULL and therefore produces no rows.
#[test]
fn distributed_unnest_nested_typed_null_array_is_empty_with_schema() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-unnest-nested-null-array-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT value FROM UNNEST(CAST(NULL AS ARRAY<ARRAY<BIGINT>>)) AS t(value)";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-unnest-nested-null-array", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    assert!(expected.is_empty());
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert!(actual.is_empty());
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// A typed NULL MAP cast is normalized to MAP_ENTRIES for row-producing
/// UNNEST, preserving key/value output schema while producing no rows.
#[test]
fn distributed_unnest_typed_null_map_is_empty_with_schema() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-unnest-null-map-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement =
        "SELECT key, value FROM UNNEST(CAST(NULL AS MAP(VARCHAR, BIGINT))) AS t(key, value)";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-unnest-null-map", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    assert!(expected.is_empty());
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert!(actual.is_empty());
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// MAP casts with temporal key members use the same typed NULL/schema path as
/// primitive maps, including the three-worker UNNEST route.
#[test]
fn distributed_unnest_typed_null_date_map_is_empty_with_schema() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-unnest-null-date-map-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement =
        "SELECT key, value FROM UNNEST(CAST(NULL AS MAP(DATE, BIGINT))) AS t(key, value)";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-unnest-null-date-map", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    assert!(expected.is_empty());
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert!(actual.is_empty());
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// Decimal MAP members retain their precision/scale in empty UNNEST output
/// and in NULL-padded rows emitted alongside a non-empty sibling array.
#[test]
fn distributed_unnest_typed_null_decimal_map_preserves_schema_and_padding() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-unnest-null-decimal-map-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    for (statement, expected_types, expected_rows) in [
        (
            "SELECT key, value FROM UNNEST(CAST(NULL AS MAP(DECIMAL(10, 2), DECIMAL(8, 3)))) AS t(key, value)",
            vec![DataType::Decimal128(10, 2), DataType::Decimal128(8, 3)],
            vec![],
        ),
        (
            "SELECT key, value, id, ord FROM UNNEST(CAST(NULL AS MAP(DECIMAL(10, 2), DECIMAL(8, 3))), ARRAY[1, 2]) WITH ORDINALITY AS t(key, value, id, ord) ORDER BY ord",
            vec![
                DataType::Decimal128(10, 2),
                DataType::Decimal128(8, 3),
                DataType::Int64,
                DataType::Int64,
            ],
            vec![
                "NULL\u{1f}NULL\u{1f}1\u{1f}1",
                "NULL\u{1f}NULL\u{1f}2\u{1f}2",
            ],
        ),
    ] {
        let plan = bound_plan(statement, &manager);
        let pool = QueryMemoryPool::new("distributed-unnest-null-decimal-map", 16 << 20).unwrap();
        let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
            .unwrap_or_else(|error| panic!("{statement} local: {error}"));
        let local_types = local
            .operator
            .schema()
            .fields()
            .iter()
            .map(|field| field.data_type().clone())
            .collect::<Vec<_>>();
        assert_eq!(local_types, expected_types, "{statement} local schema");
        let expected = canonical_rows(&drain(local.operator.as_mut()), true);
        drop(local);
        assert_eq!(expected, expected_rows, "{statement} local rows");
        assert_eq!(pool.snapshot().current_bytes, 0);
        let batches = execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}"));
        for batch in &batches {
            let actual_types = batch
                .schema()
                .fields()
                .iter()
                .map(|field| field.data_type().clone())
                .collect::<Vec<_>>();
            assert_eq!(
                actual_types, expected_types,
                "{statement} distributed schema"
            );
        }
        assert_eq!(
            canonical_rows(&batches, true),
            expected,
            "{statement} distributed rows"
        );
        assert_eq!(pool.snapshot().current_bytes, 0);
    }
    let _ = std::fs::remove_dir_all(directory);
}

/// SQL MAP casts recurse into one scalar ARRAY level, preserving null maps,
/// null array values, empty arrays, and null elements through fragments.
#[test]
fn distributed_map_cast_scalar_array_values_matches_local() {
    use kaveon_core::CastTarget;

    let directory = std::env::temp_dir().join(format!(
        "kaveon-map-cast-array-values-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let bigint_map = CastTarget::Map {
        key: Box::new(CastTarget::Utf8),
        value: Box::new(CastTarget::Array(Box::new(CastTarget::Int64))),
    }
    .to_arrow_type();
    let decimal_map = CastTarget::Map {
        key: Box::new(CastTarget::Utf8),
        value: Box::new(CastTarget::Array(Box::new(CastTarget::Decimal128 {
            precision: 10,
            scale: 2,
        }))),
    }
    .to_arrow_type();
    for (statement, expected_type, expected_rows) in [
        (
            "SELECT CAST(MAP(ARRAY['numbers', 'nil', 'empty'], ARRAY[ARRAY[CAST(input.id AS INTEGER), CAST(NULL AS INTEGER)], CAST(NULL AS ARRAY<INTEGER>), TRIM_ARRAY(ARRAY[CAST(1 AS INTEGER)], 1)]) AS MAP(VARCHAR, ARRAY<BIGINT>)) AS nested FROM (VALUES (1), (2), (3)) AS input(id) ORDER BY input.id",
            bigint_map.clone(),
            vec![
                "{numbers: [1, ], nil: , empty: []}",
                "{numbers: [2, ], nil: , empty: []}",
                "{numbers: [3, ], nil: , empty: []}",
            ],
        ),
        (
            "SELECT CAST(NULL AS MAP(VARCHAR, ARRAY(BIGINT))) AS nested FROM (VALUES (1), (2), (3)) AS input(id) ORDER BY input.id",
            bigint_map,
            vec!["NULL"; 3],
        ),
        (
            "SELECT CAST(MAP(ARRAY['amounts'], ARRAY[ARRAY[CAST(1.25 AS DECIMAL(8, 2)), CAST(NULL AS DECIMAL(8, 2))]]) AS MAP(VARCHAR, ARRAY(DECIMAL(10, 2)))) AS nested FROM (VALUES (1), (2), (3)) AS input(id) ORDER BY input.id",
            decimal_map,
            vec!["{amounts: [1.25, ]}"; 3],
        ),
    ] {
        let plan = bound_plan(statement, &manager);
        let pool = QueryMemoryPool::new("distributed-map-cast-array-values", 16 << 20).unwrap();
        let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
            .unwrap_or_else(|error| panic!("{statement} local: {error}"));
        assert_eq!(local.operator.schema().field(0).data_type(), &expected_type);
        let expected = canonical_rows(&drain(local.operator.as_mut()), true);
        drop(local);
        assert_eq!(expected, expected_rows, "{statement} local rows");
        assert_eq!(pool.snapshot().current_bytes, 0);
        let batches = execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}"));
        for batch in &batches {
            assert_eq!(batch.schema().field(0).data_type(), &expected_type);
        }
        assert_eq!(canonical_rows(&batches, true), expected, "{statement}");
        assert_eq!(pool.snapshot().current_bytes, 0);
    }
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn mixed_integer_union_all_promotes_to_widest_branch_type() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-union-integer-widening-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    for (statement, expected_rows) in [
        (
            "SELECT value FROM (SELECT CAST(1 AS INTEGER) AS value UNION ALL SELECT CAST(2 AS BIGINT) AS value) AS combined ORDER BY value NULLS LAST",
            vec!["1", "2"],
        ),
        (
            "SELECT value FROM (SELECT CAST(1 AS INTEGER) AS value UNION ALL SELECT CAST(2 AS BIGINT) AS value UNION ALL SELECT CAST(NULL AS BIGINT) AS value) AS combined ORDER BY value NULLS LAST",
            vec!["1", "2", "NULL"],
        ),
    ] {
        let plan = bound_plan(statement, &manager);
        let pool = QueryMemoryPool::new("mixed-integer-union-all", 16 << 20).unwrap();
        let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
            .unwrap_or_else(|error| panic!("{statement} local: {error}"));
        assert_eq!(
            local.operator.schema().field(0).data_type(),
            &DataType::Int64
        );
        let local_rows = canonical_rows(&drain(local.operator.as_mut()), true);
        drop(local);
        assert_eq!(local_rows, expected_rows, "{statement} local rows");
        let distributed = execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}"));
        for batch in &distributed {
            assert_eq!(batch.schema().field(0).data_type(), &DataType::Int64);
        }
        assert_eq!(canonical_rows(&distributed, true), expected_rows);
        assert_eq!(pool.snapshot().current_bytes, 0);
    }
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn union_distinct_mixed_integer_nulls_distributes_and_deduplicates() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-union-distinct-integer-widening-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT value FROM (VALUES (1),(1),(CAST(NULL AS BIGINT)),(CAST(NULL AS BIGINT))) AS a(value) UNION SELECT value FROM (VALUES (CAST(NULL AS BIGINT)),(2)) AS b(value) ORDER BY value NULLS FIRST";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("union-distinct-integer-widening", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    assert_eq!(
        local.operator.schema().field(0).data_type(),
        &DataType::Int64
    );
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    assert_eq!(expected, vec!["NULL", "1", "2"]);

    let distributed = execute_distributed(statement, &plan, &manager, 3, &pool)
        .unwrap_or_else(|error| panic!("{statement} distributed: {error}"));
    for batch in &distributed {
        assert_eq!(batch.schema().field(0).data_type(), &DataType::Int64);
    }
    assert_eq!(canonical_rows(&distributed, true), expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// A correlated array must be evaluated for each left row on the worker, not
/// once as a coordinator-side constant relation.
#[test]
fn distributed_correlated_lateral_unnest_matches_local_rows() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-correlated-lateral-unnest-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT x.id, u.value FROM (VALUES (1), (3)) AS x(id) CROSS JOIN LATERAL UNNEST(ARRAY[x.id, 2]) AS u(value) ORDER BY x.id, u.value";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-correlated-lateral-unnest", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(actual, vec!["1\u{1f}1", "1\u{1f}2", "3\u{1f}2", "3\u{1f}3"]);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// A LEFT JOIN LATERAL UNNEST must retain the outer row when its correlated
/// array is empty, with NULL right fields and NULL ordinality.
#[test]
fn distributed_left_correlated_lateral_unnest_null_extends_empty_arrays() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-left-correlated-lateral-unnest-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT x.id, u.value, u.ord FROM (VALUES (1, CAST(NULL AS ARRAY<BIGINT>)), (2, ARRAY[20, 30])) AS x(id, arr) LEFT JOIN LATERAL UNNEST(x.arr) WITH ORDINALITY AS u(value, ord) ON TRUE ORDER BY x.id, u.ord";
    let plan = bound_plan(statement, &manager);
    let pool =
        QueryMemoryPool::new("distributed-left-correlated-lateral-unnest", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(
        actual,
        vec![
            "1\u{1f}NULL\u{1f}NULL",
            "2\u{1f}20\u{1f}1",
            "2\u{1f}30\u{1f}2",
        ]
    );
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// Multiple correlated arrays must be zipped with NULL padding and retain the
/// one-based ordinality defined by Trino's lateral UNNEST contract.
#[test]
fn distributed_correlated_lateral_unnest_zips_arrays_with_ordinality() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-correlated-lateral-ordinality-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT x.id, u.left_value, u.right_value, u.ord FROM (VALUES (1), (2)) AS x(id) CROSS JOIN LATERAL UNNEST(ARRAY[x.id, x.id + 10], ARRAY[x.id * 100]) WITH ORDINALITY AS u(left_value, right_value, ord) ORDER BY x.id, u.ord";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-correlated-lateral-ordinality", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(
        actual,
        vec![
            "1\u{1f}1\u{1f}100\u{1f}1",
            "1\u{1f}11\u{1f}NULL\u{1f}2",
            "2\u{1f}2\u{1f}200\u{1f}1",
            "2\u{1f}12\u{1f}NULL\u{1f}2",
        ]
    );
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_correlated_lateral_unnest_matches_local_offsets() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-correlated-lateral-offset-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT x.id, u.value, u.pos FROM (VALUES (1), (3)) AS x(id) CROSS JOIN LATERAL UNNEST(ARRAY[x.id, 2]) AS u(value) WITH OFFSET AS pos ORDER BY x.id, u.pos";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-correlated-lateral-offset", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(
        actual,
        vec![
            "1\u{1f}1\u{1f}0",
            "1\u{1f}2\u{1f}1",
            "3\u{1f}3\u{1f}0",
            "3\u{1f}2\u{1f}1",
        ]
    );
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_correlated_lateral_unnest_offsets_zip_and_pad_arrays() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-correlated-lateral-offset-padding-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT x.id, u.left_value, u.right_value, u.pos FROM (VALUES (1), (2)) AS x(id) CROSS JOIN LATERAL UNNEST(ARRAY[x.id, x.id + 10], ARRAY[x.id * 100]) AS u(left_value, right_value) WITH OFFSET AS pos ORDER BY x.id, u.pos";
    let plan = bound_plan(statement, &manager);
    let pool =
        QueryMemoryPool::new("distributed-correlated-lateral-offset-padding", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(
        actual,
        vec![
            "1\u{1f}1\u{1f}100\u{1f}0",
            "1\u{1f}11\u{1f}NULL\u{1f}1",
            "2\u{1f}2\u{1f}200\u{1f}0",
            "2\u{1f}12\u{1f}NULL\u{1f}1",
        ]
    );
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// GROUPING SETS lowers to a bounded UNION of aggregates. Compare that
/// lowering through the local and fragment paths so a branch cannot silently
/// lose its NULL grouping key or final aggregate merge.
#[test]
fn distributed_grouping_sets_match_the_local_result() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-grouping-sets-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT region, platform, COUNT(*) AS n FROM events GROUP BY GROUPING SETS ((region), (platform), ()) ORDER BY 3 DESC, 1";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-grouping-sets", 32 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// ROLLUP emits one branch for each prefix of its key list, followed by the
/// grand total.  Keep a nullable source dimension in the fixture so the
/// distributed UNION/aggregate lowering cannot confuse a source NULL with a
/// subtotal NULL.  The grouping masks and the complete row set must match the
/// node-local path exactly.
#[test]
fn distributed_rollup_preserves_subtotals_grand_total_and_null_dimensions() {
    let directory = std::env::temp_dir().join(format!("kaveon-rollup-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT region, industry, GROUPING(region), GROUPING(industry), GROUPING_ID(region, industry), COUNT(*) AS n FROM events GROUP BY ROLLUP (region, industry)";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-rollup", 32 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let distributed = execute_distributed(statement, &plan, &manager, 3, &pool)
        .unwrap_or_else(|error| panic!("{statement} distributed: {error}"));
    assert_eq!(
        distributed[0].schema().field(2).data_type(),
        &DataType::Int32,
        "GROUPING(region) follows Trino INTEGER metadata"
    );
    assert_eq!(
        distributed[0].schema().field(3).data_type(),
        &DataType::Int32,
        "GROUPING(industry) follows Trino INTEGER metadata"
    );
    let actual = canonical_rows(&distributed, false);
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);

    let masks = actual
        .iter()
        .filter_map(|row| row.rsplit('\u{1f}').nth(1))
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(masks, ["0", "1", "3"].into_iter().collect());
    // A source NULL industry is present in the detail rows, while the
    // industry subtotal and grand total also carry NULL in that position.
    assert!(
        actual
            .iter()
            .any(|row| { row.contains("NULL\u{1f}0\u{1f}0\u{1f}") })
    );
    assert!(
        actual
            .iter()
            .any(|row| { row.starts_with("NULL\u{1f}NULL\u{1f}1\u{1f}1\u{1f}3\u{1f}") })
    );
    let _ = std::fs::remove_dir_all(directory);
}

/// SQL Server/ClickHouse modifier syntax must produce the same distributed
/// result as the explicit ROLLUP/CUBE expressions.
#[test]
fn distributed_group_by_rollup_and_cube_modifiers_match_explicit_forms() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-grouping-modifiers-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let pool = QueryMemoryPool::new("distributed-grouping-modifiers", 32 << 20).unwrap();
    for (modifier, explicit) in [
        ("WITH ROLLUP", "ROLLUP (region, industry)"),
        ("WITH CUBE", "CUBE (region, industry)"),
    ] {
        let modifier_sql = format!(
            "SELECT region, industry, COUNT(*) AS n FROM events GROUP BY region, industry {modifier}"
        );
        let explicit_sql =
            format!("SELECT region, industry, COUNT(*) AS n FROM events GROUP BY {explicit}");
        let modifier_plan = bound_plan(&modifier_sql, &manager);
        let explicit_plan = bound_plan(&explicit_sql, &manager);
        let modifier_rows = canonical_rows(
            &execute_distributed(&modifier_sql, &modifier_plan, &manager, 3, &pool)
                .unwrap_or_else(|error| panic!("{modifier_sql} distributed: {error}")),
            false,
        );
        let explicit_rows = canonical_rows(
            &execute_distributed(&explicit_sql, &explicit_plan, &manager, 3, &pool)
                .unwrap_or_else(|error| panic!("{explicit_sql} distributed: {error}")),
            false,
        );
        assert_eq!(modifier_rows, explicit_rows, "modifier {modifier}");
        assert_eq!(pool.snapshot().current_bytes, 0);
    }
    let _ = std::fs::remove_dir_all(directory);
}

/// `GROUPING` distinguishes a real NULL dimension from the NULL introduced by
/// a rolled-up grouping set.  `GROUPING_ID` combines those branch markers in
/// Trino's left-to-right bit order.  Compare the complete CUBE through the
/// local and fragment paths so both the masks and the nullable keys survive
/// the UNION/aggregate merge.
#[test]
fn distributed_grouping_id_preserves_null_dimensions_and_masks() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-grouping-id-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT industry, region, GROUPING(industry), GROUPING(region), GROUPING_ID(industry, region), COUNT(*) AS n FROM events GROUP BY CUBE (industry, region)";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-grouping-id", 32 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let distributed = execute_distributed(statement, &plan, &manager, 3, &pool)
        .unwrap_or_else(|error| panic!("{statement} distributed: {error}"));
    assert_eq!(
        distributed[0].schema().field(4).data_type(),
        &DataType::Int32,
        "GROUPING_ID follows Trino INTEGER metadata"
    );
    let actual = canonical_rows(&distributed, false);
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);

    let masks = actual
        .iter()
        .filter_map(|row| row.rsplit('\u{1f}').nth(1))
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(masks, ["0", "1", "2", "3"].into_iter().collect());
    assert!(actual.iter().any(|row| row.starts_with("NULL\u{1f}")));
    assert!(
        actual
            .iter()
            .any(|row| row.starts_with("NULL\u{1f}NULL\u{1f}1\u{1f}1\u{1f}3\u{1f}"))
    );
    let _ = std::fs::remove_dir_all(directory);
}

/// `JOIN ... USING` must reach the same qualified equality keys through the
/// fragment planner as it does through the node-local planner.
/// Correlated scalar ORDER BY/OFFSET/LIMIT must page per correlated key before
/// evaluating the outer comparison, and the distributed result must match the
/// local plan exactly.
#[test]
fn distributed_correlated_scalar_ordered_offset_limit_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-correlated-scalar-offset-limit-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT COUNT(*) AS n FROM events e WHERE e.actions > (SELECT i.actions FROM events i WHERE i.user_id = e.user_id ORDER BY i.actions OFFSET 1 LIMIT 1)";
    let plan = bound_plan(statement, &manager);
    let pool =
        QueryMemoryPool::new("distributed-correlated-scalar-offset-limit", 256 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// An uncorrelated scalar subquery nested inside a scalar function must be
/// lowered before expression binding.  Compare the function form through the
/// local and three-worker fragment paths so the scalar relation cannot be
/// dropped or evaluated once per worker with different results.
#[test]
fn distributed_scalar_subquery_inside_function_matches_local() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-scalar-function-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT country, COALESCE((SELECT MAX(actions) FROM events), 0) AS max_actions, CASE WHEN (SELECT COUNT(*) FROM events) > 0 THEN 1 ELSE 0 END AS has_rows FROM events GROUP BY country ORDER BY country";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-scalar-function", 32 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_join_using_matches_the_local_result() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-join-using-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement =
        "SELECT u.user_id, p.locale FROM events u JOIN users p USING (user_id) ORDER BY 1 LIMIT 10";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-join-using", 32 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_composite_join_using_matches_the_local_result() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-join-composite-using-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT u.user_id, u.region, p.country FROM events u JOIN events p USING (user_id, region) ORDER BY 1, 2, 3 LIMIT 20";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-composite-using", 32 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_derived_composite_join_using_matches_the_local_result() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-join-derived-composite-using-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT u.user_id, u.region, p.country FROM (SELECT user_id, region FROM events) u JOIN (SELECT user_id, region, country FROM events) p USING (user_id, region) ORDER BY 1, 2, 3 LIMIT 20";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-derived-composite-using", 32 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_wildcard_derived_join_using_matches_the_local_result() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-join-wildcard-derived-using-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT u.user_id, p.locale FROM (SELECT * FROM events) u JOIN users p USING (user_id) ORDER BY 1 LIMIT 10";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-wildcard-derived-using", 32 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_uncorrelated_lateral_join_using_matches_the_local_result() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-join-uncorrelated-lateral-using-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT u.user_id, o.actions FROM users u JOIN LATERAL (SELECT user_id, actions FROM events) o USING (user_id) ORDER BY 1, 2 LIMIT 10";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-uncorrelated-lateral-using", 32 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_derived_column_alias_join_using_matches_the_local_result() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-join-derived-column-alias-using-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT u.uid, o.actions FROM (SELECT user_id FROM users) u(uid) JOIN (SELECT user_id, actions FROM events) o(uid, actions) USING (uid) ORDER BY 1, 2 LIMIT 10";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-derived-column-alias-using", 32 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn correlated_equality_lateral_join_using_matches_the_local_result() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-join-correlated-lateral-using-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT u.user_id, o.actions FROM users u JOIN LATERAL (SELECT user_id, actions FROM events WHERE events.user_id = u.user_id) o USING (user_id) ORDER BY u.user_id, o.actions LIMIT 10";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("correlated-lateral-using", 32 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool).unwrap();
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool).unwrap(),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn correlated_residual_lateral_join_using_matches_the_local_result() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-join-correlated-residual-lateral-using-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT u.user_id, o.actions FROM users u JOIN LATERAL (SELECT user_id, actions FROM events WHERE events.user_id = u.user_id AND actions > u.user_id) o USING (user_id) ORDER BY u.user_id, o.actions LIMIT 10";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("correlated-residual-lateral-using", 32 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn correlated_residual_left_lateral_join_using_matches_the_local_result() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-join-correlated-residual-left-lateral-using-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT u.user_id, o.actions FROM (VALUES (1), (9999)) AS u(user_id) LEFT JOIN LATERAL (SELECT user_id, actions FROM events WHERE events.user_id = u.user_id AND actions > u.user_id) o USING (user_id) ORDER BY u.user_id, o.actions";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("correlated-residual-left-lateral-using", 32 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// A correlated LEFT LATERAL join with an explicit ON predicate must retain
/// unmatched outer rows and match the local null-extension semantics across
/// distributed fragments.
#[test]
fn correlated_left_lateral_join_on_matches_local_null_extension() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-left-lateral-on-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT u.user_id, o.actions FROM (VALUES (1), (9999)) AS u(user_id) LEFT JOIN LATERAL (SELECT events.user_id, events.actions FROM events WHERE events.user_id = u.user_id AND events.actions > u.user_id) AS o ON o.user_id = u.user_id ORDER BY u.user_id, o.actions";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-left-lateral-on", 32 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert!(actual.iter().any(|row| row.starts_with("9999\u{1f}NULL")));
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// A correlated EXISTS with a positive OFFSET must retain the per-key
/// cardinality test when the outer rows are distributed across workers.
#[test]
fn distributed_correlated_exists_offset_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-correlated-exists-offset-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT t.user_id, t.actions FROM events t WHERE EXISTS (SELECT * FROM events o WHERE o.user_id = t.user_id OFFSET 1) ORDER BY t.user_id, t.actions LIMIT 12";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-correlated-exists-offset", 32 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(actual.len(), 12);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// Positive OFFSET remains decorrelatable when the per-key identity is a
/// composite equality key; the unsupported boundary is non-equality residuals.
#[test]
fn distributed_correlated_exists_composite_offset_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-correlated-exists-composite-offset-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT t.user_id, t.actions FROM events t WHERE EXISTS (SELECT * FROM events o WHERE o.user_id = t.user_id AND o.actions = t.actions OFFSET 1) ORDER BY t.user_id, t.actions LIMIT 12";
    let plan = bound_plan(statement, &manager);
    let pool =
        QueryMemoryPool::new("distributed-correlated-exists-composite-offset", 32 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_correlated_lateral_ordered_limit_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-correlated-lateral-limit-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT t.user_id, x.actions FROM events t CROSS JOIN LATERAL (SELECT o.actions FROM events o WHERE o.user_id = t.user_id ORDER BY o.actions LIMIT 1) x ORDER BY t.user_id, x.actions LIMIT 12";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-correlated-lateral-limit", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// OFFSET on an ungrouped correlated scalar aggregate produces the scalar
/// subquery's NULL row in Trino; keep that lowering identical on workers.
#[test]
fn distributed_correlated_scalar_aggregate_offset_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-correlated-scalar-aggregate-offset-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT t.user_id, (SELECT SUM(i.actions) FROM events i WHERE i.user_id = t.user_id OFFSET 1) AS delayed_total FROM events t ORDER BY t.user_id, t.actions LIMIT 12";
    let plan = bound_plan(statement, &manager);
    let pool =
        QueryMemoryPool::new("distributed-correlated-scalar-aggregate-offset", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert!(actual.iter().all(|row| row.ends_with('\u{1f}')));
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_correlated_scalar_union_limit_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-correlated-scalar-union-limit-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT e.user_id, (SELECT value FROM (SELECT i.actions AS value FROM events i WHERE i.user_id = e.user_id UNION ALL SELECT i.actions + 10 AS value FROM events i WHERE i.user_id = e.user_id) AS candidates ORDER BY value LIMIT 1) AS first_value FROM events e ORDER BY e.user_id LIMIT 12";
    let plan = bound_plan(statement, &manager);
    let pool =
        QueryMemoryPool::new("distributed-correlated-scalar-union-limit", 256 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(actual.len(), 12);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// An empty build side must publish an empty runtime filter to every worker;
/// the probe must short-circuit without producing rows or retaining memory.
#[test]
fn distributed_empty_build_runtime_filter_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-empty-build-runtime-filter-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let mut catalog = MemoryCatalog::new(
        "lake",
        StorageType::Local {
            base_path: PathBuf::from(&directory),
        },
    )
    .with_schema("events");
    let events_meta = write(&directory, "events.parquet", &batch(&events(), true));
    catalog.register_table("events", events_meta).unwrap();
    let empty_schema = Arc::new(Schema::new(vec![Field::new(
        "user_id",
        DataType::Int64,
        true,
    )]));
    let empty = RecordBatch::new_empty(empty_schema);
    let empty_meta = write(&directory, "empty.parquet", &empty);
    catalog.register_table("events", empty_meta).unwrap();
    let mut manager = CatalogManager::new("lake", "events");
    manager.register_catalog(Box::new(catalog));

    let statement = "SELECT e.user_id, b.user_id FROM events e JOIN empty b ON e.user_id = b.user_id ORDER BY e.user_id";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-empty-build-runtime-filter", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    assert!(expected.is_empty());
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// Nested map/ROW null-safe comparison must remain order-independent and
/// two-valued when the same values arrive through distributed fragments.
#[test]
fn distributed_map_row_null_safe_comparison_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-map-row-null-safe-comparison-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT MAP(ARRAY['a', 'b'], ARRAY[10, CAST(NULL AS BIGINT)]) IS NOT DISTINCT FROM MAP(ARRAY['b', 'a'], ARRAY[CAST(NULL AS BIGINT), 10]) AS maps_same, ROW(1, CAST(NULL AS BIGINT)) IS NOT DISTINCT FROM ROW(1, CAST(NULL AS BIGINT)) AS rows_same, ROW(MAP(ARRAY['a'], ARRAY[CAST(NULL AS BIGINT)])) IS NOT DISTINCT FROM ROW(MAP(ARRAY['a'], ARRAY[CAST(NULL AS BIGINT)])) AS nested_same FROM (VALUES (1), (2), (3)) AS input(id) ORDER BY input.id";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-map-row-null-safe-comparison", 32 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(actual, vec!["true\u{1f}true\u{1f}true"; 3]);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// Lexicographic ROW ordering must recurse through nested ROW fields and
/// preserve three-valued NULL propagation on every distributed fragment.
#[test]
fn distributed_nested_row_ordered_comparison_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-nested-row-ordered-comparison-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT ROW(ROW(1, 2), 3) < ROW(ROW(1, 3), 3) AS nested_less, ROW(ROW(2, CAST(NULL AS BIGINT)), 0) > ROW(ROW(1, 99), 0) AS nested_later, ROW(ROW(1, CAST(NULL AS BIGINT)), 3) < ROW(ROW(1, 3), 3) AS nested_unknown FROM (VALUES (1), (2), (3)) AS input(id) ORDER BY input.id";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-nested-row-ordered-comparison", 32 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(actual, vec!["true\u{1f}true\u{1f}NULL"; 3]);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn derived_values_join_using_matches_the_local_result() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-join-derived-values-using-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT l.id, r.actions FROM (VALUES (1), (2)) AS l(id) JOIN (VALUES (1, 10), (3, 30)) AS r(id, actions) USING (id) ORDER BY l.id, r.actions";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("derived-values-using", 32 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_dictionary_numeric_join_key_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-dictionary-numeric-join-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let mut catalog = MemoryCatalog::new(
        "lake",
        StorageType::Local {
            base_path: PathBuf::from(&directory),
        },
    )
    .with_schema("events");
    let schema = Arc::new(Schema::new(vec![Field::new(
        "key",
        DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Int32)),
        true,
    )]));
    let left_key = DictionaryArray::<Int32Type>::try_new(
        Int32Array::from(vec![Some(0), Some(1), Some(2)]),
        Arc::new(Int32Array::from(vec![Some(i32::MIN), Some(i32::MAX), None])),
    )
    .unwrap();
    let right_key = DictionaryArray::<Int32Type>::try_new(
        Int32Array::from(vec![Some(1), Some(0), Some(2)]),
        Arc::new(Int32Array::from(vec![Some(i32::MIN), Some(i32::MAX), None])),
    )
    .unwrap();
    let left = RecordBatch::try_new(schema.clone(), vec![Arc::new(left_key)]).unwrap();
    let right = RecordBatch::try_new(schema, vec![Arc::new(right_key)]).unwrap();
    catalog
        .register_table(
            "events",
            TableMeta {
                name: "left".into(),
                ..write(&directory, "left.parquet", &left)
            },
        )
        .unwrap();
    catalog
        .register_table(
            "events",
            TableMeta {
                name: "right".into(),
                ..write(&directory, "right.parquet", &right)
            },
        )
        .unwrap();
    let mut manager = CatalogManager::new("lake", "events");
    manager.register_catalog(Box::new(catalog));
    let statement = "SELECT l.key FROM left l JOIN right r USING (key) ORDER BY l.key";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-dictionary-numeric-join", 32 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool).unwrap();
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool).unwrap(),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(actual.len(), 2);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_float_join_keys_match_local() {
    fn run(value_type: DataType, left_values: ArrayRef, right_values: ArrayRef, label: &str) {
        let directory = std::env::temp_dir().join(format!(
            "kaveon-dictionary-float-join-{label}-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let mut catalog = MemoryCatalog::new(
            "lake",
            StorageType::Local {
                base_path: PathBuf::from(&directory),
            },
        )
        .with_schema("events");
        let schema = Arc::new(Schema::new(vec![Field::new("key", value_type, true)]));
        let left_key = left_values;
        let right_key = right_values;
        let left = RecordBatch::try_new(Arc::clone(&schema), vec![left_key]).unwrap();
        let right = RecordBatch::try_new(schema, vec![right_key]).unwrap();
        catalog
            .register_table(
                "events",
                TableMeta {
                    name: "left".into(),
                    ..write(&directory, "left.parquet", &left)
                },
            )
            .unwrap();
        catalog
            .register_table(
                "events",
                TableMeta {
                    name: "right".into(),
                    ..write(&directory, "right.parquet", &right)
                },
            )
            .unwrap();
        let mut manager = CatalogManager::new("lake", "events");
        manager.register_catalog(Box::new(catalog));
        let statement = "SELECT l.key FROM left l JOIN right r USING (key) ORDER BY l.key";
        let plan = bound_plan(statement, &manager);
        let pool = QueryMemoryPool::new("distributed-float-join", 32 << 20).unwrap();
        let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool).unwrap();
        let expected = canonical_rows(&drain(local.operator.as_mut()), true);
        drop(local);
        let actual = canonical_rows(
            &execute_distributed(statement, &plan, &manager, 3, &pool).unwrap(),
            true,
        );
        assert_eq!(actual, expected);
        assert_eq!(actual, vec!["-0.0".to_owned()]);
        assert_eq!(pool.snapshot().current_bytes, 0);
        let _ = std::fs::remove_dir_all(directory);
    }

    run(
        DataType::Float32,
        Arc::new(Float32Array::from(vec![
            Some(-0.0),
            Some(f32::NAN),
            Some(1.5),
            None,
        ])),
        Arc::new(Float32Array::from(vec![
            Some(0.0),
            Some(f32::NAN),
            Some(2.5),
            None,
        ])),
        "f32",
    );
    run(
        DataType::Float64,
        Arc::new(Float64Array::from(vec![
            Some(-0.0),
            Some(f64::NAN),
            Some(1.5),
            None,
        ])),
        Arc::new(Float64Array::from(vec![
            Some(0.0),
            Some(f64::NAN),
            Some(2.5),
            None,
        ])),
        "f64",
    );
}

#[test]
fn distributed_temporal_join_keys_match_local() {
    fn run(value_type: DataType, left_values: ArrayRef, right_values: ArrayRef, label: &str) {
        let directory = std::env::temp_dir().join(format!(
            "kaveon-temporal-join-{label}-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let mut catalog = MemoryCatalog::new(
            "lake",
            StorageType::Local {
                base_path: PathBuf::from(&directory),
            },
        )
        .with_schema("events");
        let schema = Arc::new(Schema::new(vec![Field::new("key", value_type, true)]));
        let left = RecordBatch::try_new(Arc::clone(&schema), vec![left_values]).unwrap();
        let right = RecordBatch::try_new(schema, vec![right_values]).unwrap();
        catalog
            .register_table(
                "events",
                TableMeta {
                    name: "left".into(),
                    ..write(&directory, "left.parquet", &left)
                },
            )
            .unwrap();
        catalog
            .register_table(
                "events",
                TableMeta {
                    name: "right".into(),
                    ..write(&directory, "right.parquet", &right)
                },
            )
            .unwrap();
        let mut manager = CatalogManager::new("lake", "events");
        manager.register_catalog(Box::new(catalog));
        let statement = "SELECT l.key FROM left l JOIN right r USING (key) ORDER BY l.key";
        let plan = bound_plan(statement, &manager);
        let pool = QueryMemoryPool::new("distributed-temporal-join", 32 << 20).unwrap();
        let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool).unwrap();
        let expected = canonical_rows(&drain(local.operator.as_mut()), true);
        drop(local);
        let actual = canonical_rows(
            &execute_distributed(statement, &plan, &manager, 3, &pool).unwrap(),
            true,
        );
        assert_eq!(actual, expected);
        assert_eq!(actual.len(), 2);
        assert_eq!(pool.snapshot().current_bytes, 0);
        let _ = std::fs::remove_dir_all(directory);
    }

    run(
        DataType::Date32,
        Arc::new(Date32Array::from(vec![
            Some(i32::MIN),
            Some(i32::MAX),
            None,
        ])),
        Arc::new(Date32Array::from(vec![
            Some(i32::MIN),
            Some(i32::MAX),
            None,
        ])),
        "date32",
    );
    run(
        DataType::Date64,
        Arc::new(Date64Array::from(vec![
            Some(i64::MIN),
            Some(i64::MAX),
            None,
        ])),
        Arc::new(Date64Array::from(vec![
            Some(i64::MIN),
            Some(i64::MAX),
            None,
        ])),
        "date64",
    );
    run(
        DataType::Time32(arrow::datatypes::TimeUnit::Millisecond),
        Arc::new(Time32MillisecondArray::from(vec![
            Some(i32::MIN),
            Some(i32::MAX),
            None,
        ])),
        Arc::new(Time32MillisecondArray::from(vec![
            Some(i32::MIN),
            Some(i32::MAX),
            None,
        ])),
        "time32",
    );
    run(
        DataType::Time64(arrow::datatypes::TimeUnit::Nanosecond),
        Arc::new(Time64NanosecondArray::from(vec![
            Some(i64::MIN),
            Some(i64::MAX),
            None,
        ])),
        Arc::new(Time64NanosecondArray::from(vec![
            Some(i64::MIN),
            Some(i64::MAX),
            None,
        ])),
        "time64",
    );
    run(
        DataType::Timestamp(arrow::datatypes::TimeUnit::Second, None),
        Arc::new(TimestampSecondArray::from(vec![
            Some(i64::MIN),
            Some(i64::MAX),
            None,
        ])),
        Arc::new(TimestampSecondArray::from(vec![
            Some(i64::MIN),
            Some(i64::MAX),
            None,
        ])),
        "timestamp",
    );
}

#[test]
fn distributed_decimal_join_keys_match_local() {
    fn run(value_type: DataType, left_values: ArrayRef, right_values: ArrayRef, label: &str) {
        let directory = std::env::temp_dir().join(format!(
            "kaveon-decimal-join-{label}-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let mut catalog = MemoryCatalog::new(
            "lake",
            StorageType::Local {
                base_path: PathBuf::from(&directory),
            },
        )
        .with_schema("events");
        let schema = Arc::new(Schema::new(vec![Field::new("key", value_type, true)]));
        let left = RecordBatch::try_new(Arc::clone(&schema), vec![left_values]).unwrap();
        let right = RecordBatch::try_new(schema, vec![right_values]).unwrap();
        catalog
            .register_table(
                "events",
                TableMeta {
                    name: "left".into(),
                    ..write(&directory, "left.parquet", &left)
                },
            )
            .unwrap();
        catalog
            .register_table(
                "events",
                TableMeta {
                    name: "right".into(),
                    ..write(&directory, "right.parquet", &right)
                },
            )
            .unwrap();
        let mut manager = CatalogManager::new("lake", "events");
        manager.register_catalog(Box::new(catalog));
        let statement = "SELECT l.key FROM left l JOIN right r USING (key) ORDER BY l.key";
        let plan = bound_plan(statement, &manager);
        let pool = QueryMemoryPool::new("distributed-decimal-join", 32 << 20).unwrap();
        let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool).unwrap();
        let expected = canonical_rows(&drain(local.operator.as_mut()), true);
        drop(local);
        let actual = canonical_rows(
            &execute_distributed(statement, &plan, &manager, 3, &pool).unwrap(),
            true,
        );
        assert_eq!(actual, expected);
        assert_eq!(actual.len(), 2);
        assert_eq!(pool.snapshot().current_bytes, 0);
        let _ = std::fs::remove_dir_all(directory);
    }

    run(
        DataType::Decimal128(38, 2),
        Arc::new(
            Decimal128Array::from(vec![Some(i128::MIN), Some(i128::MAX), None])
                .with_precision_and_scale(38, 2)
                .unwrap(),
        ),
        Arc::new(
            Decimal128Array::from(vec![Some(i128::MIN), Some(i128::MAX), None])
                .with_precision_and_scale(38, 2)
                .unwrap(),
        ),
        "decimal128",
    );
    run(
        DataType::Decimal256(76, 3),
        Arc::new(
            Decimal256Array::from(vec![
                Some(arrow::datatypes::i256::MIN),
                Some(arrow::datatypes::i256::MAX),
                None,
            ])
            .with_precision_and_scale(76, 3)
            .unwrap(),
        ),
        Arc::new(
            Decimal256Array::from(vec![
                Some(arrow::datatypes::i256::MIN),
                Some(arrow::datatypes::i256::MAX),
                None,
            ])
            .with_precision_and_scale(76, 3)
            .unwrap(),
        ),
        "decimal256",
    );
}

#[test]
fn distributed_dictionary_integer_join_keys_match_local() {
    fn run(value_type: DataType, left_values: ArrayRef, right_values: ArrayRef, label: &str) {
        let directory = std::env::temp_dir().join(format!(
            "kaveon-dictionary-integer-join-{label}-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let mut catalog = MemoryCatalog::new(
            "lake",
            StorageType::Local {
                base_path: PathBuf::from(&directory),
            },
        )
        .with_schema("events");
        let schema = Arc::new(Schema::new(vec![Field::new("key", value_type, true)]));
        let left = RecordBatch::try_new(Arc::clone(&schema), vec![left_values]).unwrap();
        let right = RecordBatch::try_new(schema, vec![right_values]).unwrap();
        catalog
            .register_table(
                "events",
                TableMeta {
                    name: "left".into(),
                    ..write(&directory, "left.parquet", &left)
                },
            )
            .unwrap();
        catalog
            .register_table(
                "events",
                TableMeta {
                    name: "right".into(),
                    ..write(&directory, "right.parquet", &right)
                },
            )
            .unwrap();
        let mut manager = CatalogManager::new("lake", "events");
        manager.register_catalog(Box::new(catalog));
        let statement = "SELECT l.key FROM left l JOIN right r USING (key) ORDER BY l.key";
        let plan = bound_plan(statement, &manager);
        let pool = QueryMemoryPool::new("distributed-dictionary-integer-join", 32 << 20).unwrap();
        let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool).unwrap();
        let expected = canonical_rows(&drain(local.operator.as_mut()), true);
        drop(local);
        let actual = canonical_rows(
            &execute_distributed(statement, &plan, &manager, 3, &pool).unwrap(),
            true,
        );
        assert_eq!(actual, expected);
        assert_eq!(actual.len(), 2);
        assert_eq!(pool.snapshot().current_bytes, 0);
        let _ = std::fs::remove_dir_all(directory);
    }

    run(
        DataType::Int8,
        Arc::new(Int8Array::from(vec![Some(i8::MIN), Some(i8::MAX), None])),
        Arc::new(Int8Array::from(vec![Some(i8::MIN), Some(i8::MAX), None])),
        "int8",
    );
    run(
        DataType::Int16,
        Arc::new(Int16Array::from(vec![Some(i16::MIN), Some(i16::MAX), None])),
        Arc::new(Int16Array::from(vec![Some(i16::MIN), Some(i16::MAX), None])),
        "int16",
    );
    run(
        DataType::Int64,
        Arc::new(Int64Array::from(vec![Some(i64::MIN), Some(i64::MAX), None])),
        Arc::new(Int64Array::from(vec![Some(i64::MIN), Some(i64::MAX), None])),
        "int64",
    );
    run(
        DataType::UInt8,
        Arc::new(UInt8Array::from(vec![Some(u8::MIN), Some(u8::MAX), None])),
        Arc::new(UInt8Array::from(vec![Some(u8::MIN), Some(u8::MAX), None])),
        "uint8",
    );
    run(
        DataType::UInt16,
        Arc::new(UInt16Array::from(vec![
            Some(u16::MIN),
            Some(u16::MAX),
            None,
        ])),
        Arc::new(UInt16Array::from(vec![
            Some(u16::MIN),
            Some(u16::MAX),
            None,
        ])),
        "uint16",
    );
    run(
        DataType::UInt64,
        Arc::new(UInt64Array::from(vec![
            Some(u64::MIN),
            Some(u64::MAX),
            None,
        ])),
        Arc::new(UInt64Array::from(vec![
            Some(u64::MIN),
            Some(u64::MAX),
            None,
        ])),
        "uint64",
    );
}

#[test]
fn distributed_integer_join_index_widths_match_local() {
    fn run(value_type: DataType, left: ArrayRef, right: ArrayRef, label: &str) {
        let directory = std::env::temp_dir().join(format!(
            "kaveon-integer-index-width-{label}-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let mut catalog = MemoryCatalog::new(
            "lake",
            StorageType::Local {
                base_path: PathBuf::from(&directory),
            },
        )
        .with_schema("events");
        let schema = Arc::new(Schema::new(vec![Field::new("key", value_type, true)]));
        let left_batch = RecordBatch::try_new(Arc::clone(&schema), vec![left]).unwrap();
        let right_batch = RecordBatch::try_new(schema, vec![right]).unwrap();
        catalog
            .register_table(
                "events",
                TableMeta {
                    name: "left".into(),
                    ..write(&directory, "left.parquet", &left_batch)
                },
            )
            .unwrap();
        catalog
            .register_table(
                "events",
                TableMeta {
                    name: "right".into(),
                    ..write(&directory, "right.parquet", &right_batch)
                },
            )
            .unwrap();
        let mut manager = CatalogManager::new("lake", "events");
        manager.register_catalog(Box::new(catalog));
        let statement = "SELECT l.key FROM left l JOIN right r USING (key) ORDER BY l.key";
        let plan = bound_plan(statement, &manager);
        let pool = QueryMemoryPool::new("distributed-integer-index-width", 32 << 20).unwrap();
        let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool).unwrap();
        let expected = canonical_rows(&drain(local.operator.as_mut()), true);
        drop(local);
        let actual = canonical_rows(
            &execute_distributed(statement, &plan, &manager, 3, &pool).unwrap(),
            true,
        );
        assert_eq!(actual, expected);
        assert_eq!(actual.len(), 2);
        assert_eq!(pool.snapshot().current_bytes, 0);
        let _ = std::fs::remove_dir_all(directory);
    }
    run(
        DataType::Int8,
        Arc::new(Int8Array::from(vec![Some(i8::MIN), Some(i8::MAX), None])),
        Arc::new(Int8Array::from(vec![Some(i8::MIN), Some(i8::MAX), None])),
        "int8",
    );
    run(
        DataType::Int16,
        Arc::new(Int16Array::from(vec![Some(i16::MIN), Some(i16::MAX), None])),
        Arc::new(Int16Array::from(vec![Some(i16::MIN), Some(i16::MAX), None])),
        "int16",
    );
    run(
        DataType::Int64,
        Arc::new(Int64Array::from(vec![Some(i64::MIN), Some(i64::MAX), None])),
        Arc::new(Int64Array::from(vec![Some(i64::MIN), Some(i64::MAX), None])),
        "int64",
    );
    run(
        DataType::UInt8,
        Arc::new(UInt8Array::from(vec![Some(u8::MIN), Some(u8::MAX), None])),
        Arc::new(UInt8Array::from(vec![Some(u8::MIN), Some(u8::MAX), None])),
        "uint8",
    );
    run(
        DataType::UInt16,
        Arc::new(UInt16Array::from(vec![
            Some(u16::MIN),
            Some(u16::MAX),
            None,
        ])),
        Arc::new(UInt16Array::from(vec![
            Some(u16::MIN),
            Some(u16::MAX),
            None,
        ])),
        "uint16",
    );
    run(
        DataType::UInt64,
        Arc::new(UInt64Array::from(vec![
            Some(u64::MIN),
            Some(u64::MAX),
            None,
        ])),
        Arc::new(UInt64Array::from(vec![
            Some(u64::MIN),
            Some(u64::MAX),
            None,
        ])),
        "uint64",
    );
}

#[test]
fn distributed_array_has_duplicates_nested_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-array-has-duplicates-nested-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT ARRAY_HAS_DUPLICATES(ARRAY[ARRAY[1, 2], ARRAY[1, 2]]) AS duplicate_arrays, ARRAY_HAS_DUPLICATES(ARRAY[ARRAY[1, 2], ARRAY[2, 1]]) AS distinct_arrays FROM events LIMIT 1";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-array-has-duplicates-nested", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool).unwrap();
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool).unwrap(),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(actual, vec![String::from("true\u{1f}false")]);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_array_first_last_match_local_for_empty_and_null_literals() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-array-first-last-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT ARRAY_FIRST(ARRAY[4, 5]) AS first_value, ARRAY_LAST(ARRAY[4, 5]) AS last_value, ARRAY_FIRST(ARRAY_SLICE(ARRAY[4, 5], 1, 0, 1)) AS empty_first, ARRAY_LAST(ARRAY_SLICE(ARRAY[4, 5], 1, 0, 1)) AS empty_last, ARRAY_FIRST(ARRAY[NULL]) AS null_first, ARRAY_LAST(ARRAY[1, NULL]) AS null_last FROM events LIMIT 1";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-array-first-last", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool).unwrap();
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool).unwrap(),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_map_concat_null_input_matches_local() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-map-concat-null-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT MAP_CONCAT(CAST(NULL AS MAP(VARCHAR, BIGINT)), MAP(ARRAY['a'], ARRAY[1])) AS merged FROM events LIMIT 1";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-map-concat-null", 16 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool).unwrap();
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    assert_eq!(expected, vec!["NULL"]);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool).unwrap(),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// Runtime filtering must preserve Float32 identity. Values above the
/// Float32 integer precision boundary are intentionally used so a filter that
/// widens or narrows through an imprecise host representation cannot admit or
/// discard a probe row differently from the exact join.
#[test]
fn distributed_float32_join_runtime_filter_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-join-float32-runtime-filter-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT l.key, r.label FROM (VALUES (CAST(16777216 AS REAL)), (CAST(16777217 AS REAL)), (CAST(16777218 AS REAL))) AS l(key) JOIN (VALUES (CAST(16777216 AS REAL), 'first'), (CAST(16777218 AS REAL), 'second')) AS r(key, label) ON l.key = r.key ORDER BY l.key, r.label";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-float32-runtime-filter", 32 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// TIME joins use their native Arrow integer representation for the bounded
/// runtime filter. The unit is part of the type check, so a millisecond value
/// cannot be reinterpreted as a nanosecond value by a distributed fragment.
#[test]
fn distributed_time_join_runtime_filter_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-join-time-runtime-filter-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT l.at, r.label FROM (VALUES (TIME '01:00:00'), (TIME '02:00:00'), (TIME '03:00:00')) AS l(at) JOIN (VALUES (TIME '01:00:00', 'first'), (TIME '03:00:00', 'third')) AS r(at, label) ON l.at = r.at ORDER BY l.at, r.label";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-time-runtime-filter", 32 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// An identity projection on the probe side must not hide an exact build-key
/// runtime predicate from the underlying scan. The local/distributed
/// differential keeps the rewrite scoped to direct columns; computed
/// projections retain the batch-level fallback.
#[test]
fn distributed_runtime_filter_crosses_probe_identity_projection() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-join-runtime-filter-projection-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT l.key, r.country FROM (SELECT user_id AS key FROM events ORDER BY user_id) l JOIN users r ON l.key = r.user_id ORDER BY l.key, r.country";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-runtime-filter-projection", 32 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// Mixed and empty window scopes must agree with the local executor.
///
/// The sweep already compares unpartitioned `OVER (ORDER BY ...)` and single-key
/// partitioned windows against the reference. These are the scopes it does not
/// reach: an empty `OVER ()`, which needs every row in one place and the one
/// result returned to all of them; a partitioned and an unpartitioned window in
/// the same statement, where repartitioning to satisfy one can break the other;
/// two different partition keys in one statement, which asks for two
/// repartitions in a single pass; and a partition key carrying NULLs, which SQL
/// groups as its own partition.
#[test]
fn distributed_mixed_window_scopes_match_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-window-mixed-scopes-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    for statement in [
        // An empty OVER (): the same grand total on every row.
        "SELECT country, actions, SUM(actions) OVER () AS total, COUNT(*) OVER () AS rows_seen FROM events WHERE user_id < 40 ORDER BY country, actions, 3, 4",
        // Mixed scopes in one statement: one window needs the country
        // partition, the other needs every row.
        "SELECT country, actions, SUM(actions) OVER (PARTITION BY country) AS by_country, SUM(actions) OVER () AS overall FROM events WHERE user_id < 40 ORDER BY country, actions, 3, 4",
        // Two different partition keys: two repartitions in one pass.
        "SELECT country, region, actions, SUM(actions) OVER (PARTITION BY country) AS by_country, SUM(actions) OVER (PARTITION BY region) AS by_region FROM events WHERE user_id < 40 ORDER BY country, region, actions, 4, 5",
        // A ranking window partitioned one way beside an ordered-frame
        // aggregate partitioned another. Over a VALUES table with a unique
        // `seq` column, because ROW_NUMBER and a ROWS frame are only
        // determined when their ORDER BY is total -- on tied rows both
        // executors can be right and still disagree, which is a flaw in the
        // assertion rather than in the engine.
        "SELECT g, h, seq, ROW_NUMBER() OVER (PARTITION BY g ORDER BY seq) AS rank_in_g, SUM(seq) OVER (PARTITION BY h ORDER BY seq ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS running_in_h FROM (VALUES (CAST('x' AS VARCHAR), CAST('p' AS VARCHAR), 1), ('x', 'q', 2), ('y', 'p', 3), ('y', 'q', 4), ('x', 'p', 5), ('y', 'p', 6)) AS t(g, h, seq) ORDER BY 1, 2, 3, 4, 5",
        // A partition key with NULLs: SQL makes NULL its own partition, and the
        // partitioner still has to route those rows somewhere deterministic.
        "SELECT k, v, SUM(v) OVER (PARTITION BY k) AS by_k, SUM(v) OVER () AS overall FROM (VALUES (CAST('a' AS VARCHAR), 1), ('a', 2), (CAST(NULL AS VARCHAR), 10), (CAST(NULL AS VARCHAR), 20), ('b', 5)) AS t(k, v) ORDER BY 1, 2, 3, 4",
    ] {
        let plan = bound_plan(statement, &manager);
        let pool = QueryMemoryPool::new("distributed-window-mixed-scopes", 256 << 20).unwrap();
        let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
            .unwrap_or_else(|error| panic!("{statement} local: {error}"));
        let expected = canonical_rows(&drain(local.operator.as_mut()), true);
        drop(local);
        assert_eq!(pool.snapshot().current_bytes, 0, "{statement} local pool");
        let actual = canonical_rows(
            &execute_distributed(statement, &plan, &manager, 3, &pool)
                .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
            true,
        );
        assert_eq!(actual, expected, "{statement}");
        assert_eq!(
            pool.snapshot().current_bytes,
            0,
            "{statement} distributed pool"
        );
    }
    let _ = std::fs::remove_dir_all(directory);
}

/// Distributed outer joins must agree with the local executor on which rows are
/// null-extended, in the shapes where partitioning can lose them.
///
/// Each statement is a hazard the rest of the sweep does not reach: a nested
/// outer join whose intermediate null-extension has to survive a second
/// repartition, an empty build side, anti-join semantics that depend on the
/// filter running after extension rather than inside the join, a composite key
/// with a NULL component, duplicate keys fanning out on both sides, and an
/// outer join under a distributed TopN ordered by the nullable column.
#[test]
fn distributed_outer_join_null_extension_matches_local_across_partitioning() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-join-outer-null-extension-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    for statement in [
        // A nested outer join: the inner RIGHT JOIN's null-extended rows have
        // to survive the outer LEFT JOIN's repartition.
        "SELECT o.user_id, o.locale, n.note FROM (SELECT e.user_id, u.locale FROM (SELECT user_id FROM events WHERE user_id < 3) e RIGHT JOIN (VALUES (1, 'en'), (2, 'fr'), (9001, 'zz')) AS u(user_id, locale) ON e.user_id = u.user_id) o LEFT JOIN (VALUES (1, 'first'), (9001, 'ninth')) AS n(user_id, note) ON o.user_id = n.user_id ORDER BY 1, 2, 3",
        // An empty build side: every right row null-extends. The mirror of the
        // sweep's existing empty-right LEFT JOIN, and not the same path.
        "SELECT l.id, r.id AS right_id, r.label FROM (SELECT id FROM (VALUES (1)) AS seed(id) WHERE id < 0) AS l(id) RIGHT JOIN (VALUES (1, 'one'), (2, 'two')) AS r(id, label) ON l.id = r.id ORDER BY 1, 2, 3",
        // Anti-join semantics: correct only if the filter runs after
        // null-extension. Pushed into the join it returns nothing.
        "SELECT l.id, l.label FROM (VALUES (1, 'keep'), (2, 'keep'), (3, 'keep')) AS l(id, label) LEFT JOIN (VALUES (2, 'match')) AS r(id, label) ON l.id = r.id WHERE r.id IS NULL ORDER BY 1, 2",
        // A composite key with a NULL component: partitioned deterministically,
        // still non-matching under SQL semantics.
        "SELECT l.a, l.b, r.tag FROM (VALUES (1, 10), (1, CAST(NULL AS BIGINT)), (2, 20)) AS l(a, b) LEFT JOIN (VALUES (1, 10, 'both'), (1, CAST(NULL AS BIGINT), 'null-b'), (2, 99, 'other-b')) AS r(a, b, tag) ON l.a = r.a AND l.b = r.b ORDER BY 1, 2, 3",
        // Duplicate keys on both sides: matches fan out, and the unmatched key
        // null-extends exactly once rather than once per partition.
        "SELECT l.id, l.tag, r.tag AS right_tag FROM (VALUES (1, 'l1'), (1, 'l2'), (3, 'l3')) AS l(id, tag) FULL JOIN (VALUES (1, 'r1'), (1, 'r2'), (4, 'r4')) AS r(id, tag) ON l.id = r.id ORDER BY 1, 2, 3",
        // An outer join under a distributed TopN ordered by the nullable
        // column: partial and final TopN must place the nulls as the local
        // executor does.
        "SELECT l.id, r.score FROM (VALUES (1), (2), (3), (4)) AS l(id) LEFT JOIN (VALUES (2, 50), (4, 10)) AS r(id, score) ON l.id = r.id ORDER BY r.score DESC NULLS LAST, l.id LIMIT 3",
    ] {
        let plan = bound_plan(statement, &manager);
        let pool = QueryMemoryPool::new("distributed-outer-null-extension", 32 << 20).unwrap();
        let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
            .unwrap_or_else(|error| panic!("{statement} local: {error}"));
        let expected = canonical_rows(&drain(local.operator.as_mut()), true);
        drop(local);
        assert_eq!(pool.snapshot().current_bytes, 0, "{statement} local pool");
        let actual = canonical_rows(
            &execute_distributed(statement, &plan, &manager, 3, &pool)
                .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
            true,
        );
        assert_eq!(actual, expected, "{statement}");
        assert_eq!(
            pool.snapshot().current_bytes,
            0,
            "{statement} distributed pool"
        );
    }
    let _ = std::fs::remove_dir_all(directory);
}

/// FULL JOIN USING must keep SQL NULL keys non-matching and preserve the
/// merged key/coalescing shape across distributed fragments.
#[test]
fn distributed_full_join_using_null_keys_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-join-full-using-null-keys-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT COALESCE(l.id, r.id) AS id, l.label, r.label FROM (VALUES (1, 'left-one'), (CAST(NULL AS BIGINT), 'left-null')) AS l(id, label) FULL JOIN (VALUES (1, 'right-one'), (2, 'right-two'), (CAST(NULL AS BIGINT), 'right-null')) AS r(id, label) USING (id) ORDER BY 1, 2, 3";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-full-join-using-null-keys", 32 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_join_using_wildcard_suppresses_the_right_key() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-join-using-star-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT * FROM events u JOIN users p USING (user_id)";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-join-using-star", 32 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    // events has 15 columns and users contributes locale/country; user_id
    // appears once because USING suppresses the right-hand key.
    assert_eq!(local.operator.schema().fields().len(), 17);
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_join_using_bare_key_resolves_to_one_output_column() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-join-using-bare-key-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT id, l_value, r_value FROM (VALUES (1, 'left-one'), (2, 'left-two')) AS l(id, l_value) JOIN (VALUES (1, 'right-one'), (3, 'right-three')) AS r(id, r_value) USING (id) ORDER BY id";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-join-using-bare-key", 32 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let schema = local.operator.schema();
    assert_eq!(
        schema
            .fields()
            .iter()
            .map(|field| field.name().as_str())
            .collect::<Vec<_>>(),
        vec!["id", "l_value", "r_value"]
    );
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    assert_eq!(expected, vec!["1\u{1f}left-one\u{1f}right-one"]);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_not_exists_preserves_null_probe_keys() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-not-exists-null-probe-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT l.id FROM (VALUES (1), (2), (CAST(NULL AS BIGINT))) AS l(id) WHERE NOT EXISTS (SELECT 1 FROM (VALUES (1), (CAST(NULL AS BIGINT))) AS r(id) WHERE r.id = l.id) ORDER BY l.id NULLS LAST";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-not-exists-null-probe", 32 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    assert_eq!(expected, vec!["2", "NULL"]);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_join_qualified_wildcard_keeps_only_left_columns() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-join-qualified-star-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT u.* FROM events u JOIN users p USING (user_id)";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-join-qualified-star", 32 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    assert_eq!(local.operator.schema().fields().len(), 15);
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_outer_using_wildcard_matches_local_coalescing() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-join-outer-using-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    for statement in [
        "SELECT * FROM events u RIGHT JOIN users p USING (user_id) ORDER BY 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16 LIMIT 20",
        "SELECT * FROM events u FULL JOIN users p USING (user_id) ORDER BY 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16 LIMIT 20",
    ] {
        let plan = bound_plan(statement, &manager);
        let pool = QueryMemoryPool::new("distributed-outer-using", 32 << 20).unwrap();
        let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
            .unwrap_or_else(|error| panic!("{statement} local: {error}"));
        let expected = canonical_rows(&drain(local.operator.as_mut()), false);
        drop(local);
        assert_eq!(pool.snapshot().current_bytes, 0);
        let actual = canonical_rows(
            &execute_distributed(statement, &plan, &manager, 3, &pool)
                .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
            false,
        );
        assert_eq!(actual, expected, "{statement}");
        assert_eq!(pool.snapshot().current_bytes, 0);
    }
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_unpartitioned_window_preserves_global_row_number_order() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-window-global-order-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT country, actions, ROW_NUMBER() OVER (ORDER BY actions DESC, country) AS rn FROM events ORDER BY rn, country LIMIT 24";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-window-global-order", 256 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_unpartitioned_rank_ties_match_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-window-global-rank-ties-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT country, actions, RANK() OVER (ORDER BY actions DESC) AS action_rank, DENSE_RANK() OVER (ORDER BY actions DESC) AS dense_rank FROM events ORDER BY actions DESC, country LIMIT 24";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-window-global-rank-ties", 256 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_partitioned_window_dense_rank_ties_matches_local() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-window-dense-rank-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT country, region, actions, DENSE_RANK() OVER (PARTITION BY region ORDER BY actions DESC) AS action_rank FROM events ORDER BY region, action_rank, country LIMIT 24";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-window-dense-rank", 256 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// NTILE assigns the larger buckets first and must preserve that assignment
/// independently inside every partition.  Keep ties and NULL ordering in the
/// window sort so the local and three-worker paths exercise the same peer
/// ordering contract as Trino.  The final result order is explicit only for
/// comparison; the global ordered window exchange remains centralized.
#[test]
fn distributed_partitioned_window_ntile_ties_and_nulls_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-window-ntile-ties-nulls-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT country, region, industry, actions, NTILE(3) OVER (PARTITION BY region ORDER BY industry NULLS FIRST, actions DESC, country, user_id) AS tile3, NTILE(5) OVER (PARTITION BY region ORDER BY industry NULLS FIRST, actions DESC, country, user_id) AS tile5 FROM events ORDER BY region, industry NULLS FIRST, actions DESC, country, user_id LIMIT 48";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-window-ntile-ties-nulls", 256 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert!(!actual.is_empty());
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// Percent-rank and cumulative-distribution are peer-aware window functions:
/// ties share a rank, while CUME_DIST advances at the end of the peer group.
/// Keep the nullable ordering column and repeated values in the partitioned
/// sort so local and three-worker execution exercise the same NULL and peer
/// boundaries as Trino. The final ordering is explicit for comparison only;
/// unpartitioned global window exchange remains centralized.
#[test]
fn distributed_partitioned_window_percent_rank_and_cume_dist_match_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-window-percent-cume-ties-nulls-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT country, region, industry, actions, PERCENT_RANK() OVER (PARTITION BY region ORDER BY industry NULLS FIRST, actions DESC) AS percent_rank, CUME_DIST() OVER (PARTITION BY region ORDER BY industry NULLS FIRST, actions DESC) AS cume_dist FROM events ORDER BY region, industry NULLS FIRST, actions DESC, country, user_id LIMIT 48";
    let plan = bound_plan(statement, &manager);
    let pool =
        QueryMemoryPool::new("distributed-window-percent-cume-ties-nulls", 256 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert!(!actual.is_empty());
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// Window expressions with different partition keys must remain gathered at
/// one final stage.  A single hash exchange cannot make both `region` and
/// `country` complete at the same worker, so compare the conservative
/// distributed plan with the local reference rather than claiming a partial
/// per-worker result is correct.
#[test]
fn distributed_mixed_partitioned_windows_match_local_reference() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-window-mixed-partitions-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT country, region, actions, ROW_NUMBER() OVER (PARTITION BY region ORDER BY actions DESC, country, user_id) AS by_region, ROW_NUMBER() OVER (PARTITION BY country ORDER BY actions DESC, region, user_id) AS by_country FROM events WHERE event_date = '2026-07-04' ORDER BY region, country, user_id LIMIT 24";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-window-mixed-partitions", 256 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// A partitioned window whose scan partitions are all empty must preserve the
/// projected input and window schema while returning no rows. This exercises
/// the distributed exchange/final stage rather than only the local operator.
#[test]
fn distributed_partitioned_window_all_empty_preserves_schema() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-window-empty-partitions-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT country, region, ROW_NUMBER() OVER (PARTITION BY region ORDER BY actions DESC, country) AS rn FROM events WHERE country = '__no_such_country__'";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-window-empty-partitions", 256 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected_schema = local.operator.schema().clone();
    let expected_batches = drain(local.operator.as_mut());
    assert!(expected_batches.iter().all(|batch| batch.num_rows() == 0));
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);

    let actual = execute_distributed(statement, &plan, &manager, 3, &pool)
        .unwrap_or_else(|error| panic!("{statement} distributed: {error}"));
    assert!(actual.iter().all(|batch| batch.num_rows() == 0));
    assert_eq!(
        actual.first().map(|batch| batch.schema().clone()),
        Some(expected_schema),
        "distributed empty window result must preserve schema"
    );
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// A distributed left join must retain the left rows and typed NULL columns
/// when the build-side partition is empty.
#[test]
fn distributed_left_join_empty_build_preserves_schema_and_null_extension() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-join-empty-build-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT l.country, r.country AS matched_country FROM events l LEFT JOIN (SELECT country, user_id FROM events WHERE country = '__no_such_country__') r ON l.user_id = r.user_id WHERE l.event_date = '2026-07-04' ORDER BY l.country, matched_country LIMIT 12";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-join-empty-build", 256 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);

    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert!(!actual.is_empty());
    assert!(actual.iter().all(|row| row.ends_with("\u{1f}NULL")));
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// QUALIFY must filter a partitioned window after ranking, on the same
/// worker-combined result that the local planner produces.
#[test]
fn distributed_partitioned_qualify_row_number_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-window-qualify-row-number-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT country, region, actions, ROW_NUMBER() OVER (PARTITION BY region ORDER BY actions DESC, country, user_id) AS rn FROM events WHERE event_date = '2026-07-04' QUALIFY rn <= 2 ORDER BY region, rn, country";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-window-qualify-row-number", 256 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert!(!actual.is_empty());
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// A bounded ROWS frame must be evaluated independently inside each
/// partition and preserve its preceding-row boundary across worker merges.
#[test]
fn distributed_partitioned_window_sum_rows_frame_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-window-sum-rows-frame-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT country, region, user_id, actions, SUM(actions) OVER (PARTITION BY region ORDER BY actions, user_id ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) AS rolling_actions FROM events WHERE event_date = '2026-07-04' ORDER BY region, actions, user_id LIMIT 18";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-window-sum-rows-frame", 256 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(actual.len(), 18);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// Trino temporal RANGE frames use an INTERVAL offset rather than a row count.
/// DATE ordering is gathered and evaluated with the same day boundary on every
/// worker, so the distributed result must remain identical to local execution.
#[test]
fn distributed_date_range_interval_day_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-window-date-range-interval-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT event_date, SUM(actions) OVER (ORDER BY event_date RANGE BETWEEN INTERVAL '2' DAY PRECEDING AND INTERVAL '1' DAY FOLLOWING) AS rolling_actions FROM events WHERE event_date BETWEEN DATE '2026-07-01' AND DATE '2026-07-10' ORDER BY event_date, user_id LIMIT 18";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-window-date-range-interval", 256 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert!(!actual.is_empty());
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// Fixed-unit temporal RANGE offsets use timestamp physical precision rather
/// than calendar arithmetic.  Keep the local and three-worker paths identical
/// while the broader distributed window exchange remains intentionally
/// centralized.
#[test]
fn distributed_timestamp_range_interval_second_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-window-timestamp-range-interval-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT event_date, SUM(actions) OVER (ORDER BY CAST(event_date AS TIMESTAMP) RANGE BETWEEN INTERVAL '86400.500' SECOND PRECEDING AND INTERVAL '86400.500' SECOND FOLLOWING) AS rolling_actions FROM events WHERE event_date BETWEEN DATE '2026-07-01' AND DATE '2026-07-10' ORDER BY event_date, user_id LIMIT 18";
    let plan = bound_plan(statement, &manager);
    let pool =
        QueryMemoryPool::new("distributed-window-timestamp-range-interval", 256 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert!(!actual.is_empty());
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_timestamp_range_explicit_millisecond_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-window-timestamp-range-millisecond-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT event_date, SUM(actions) OVER (ORDER BY CAST(event_date AS TIMESTAMP) RANGE BETWEEN INTERVAL '86400500' MILLISECOND PRECEDING AND INTERVAL '86400500' MILLISECOND FOLLOWING) AS rolling_actions FROM events WHERE event_date BETWEEN DATE '2026-07-01' AND DATE '2026-07-10' ORDER BY event_date, user_id LIMIT 18";
    let plan = bound_plan(statement, &manager);
    let pool =
        QueryMemoryPool::new("distributed-window-timestamp-range-millisecond", 256 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert!(!actual.is_empty());
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_date_range_interval_month_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-window-date-range-month-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT event_date, SUM(actions) OVER (ORDER BY event_date RANGE BETWEEN INTERVAL '1' MONTH PRECEDING AND INTERVAL '1' MONTH FOLLOWING) AS rolling_actions FROM events WHERE event_date BETWEEN DATE '2026-07-01' AND DATE '2026-07-10' ORDER BY event_date, user_id LIMIT 18";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-window-date-range-month", 256 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert!(!actual.is_empty());
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// Narrow numeric window inputs must retain Trino's widening contract after
/// the partition is exchanged: TINYINT SUM returns BIGINT rather than failing
/// in the worker's window evaluator or silently accumulating through f64.
#[test]
fn distributed_partitioned_window_sum_tinyint_widens_exactly() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-window-tinyint-sum-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT country, region, user_id, SUM(CAST(actions AS TINYINT)) OVER (PARTITION BY region ORDER BY actions, user_id ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS rolling_actions FROM events WHERE event_date = '2026-07-04' ORDER BY region, actions, user_id LIMIT 24";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-window-tinyint-sum", 256 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// A bounded GROUPS frame must advance by peer groups, not physical rows, and
/// retain those peer boundaries when the partition is merged across workers.
#[test]
fn distributed_partitioned_window_sum_groups_frame_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-window-sum-groups-frame-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT country, region, user_id, actions, SUM(actions) OVER (PARTITION BY region ORDER BY actions GROUPS BETWEEN 1 PRECEDING AND CURRENT ROW) AS grouped_actions FROM events WHERE event_date = '2026-07-04' ORDER BY region, actions, user_id LIMIT 18";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-window-sum-groups-frame", 256 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(actual.len(), 18);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// SMALLINT RANGE boundaries widen before arithmetic, preserve NULL/duplicate
/// peers, and stay partition-local after a three-worker hash exchange.
#[test]
fn distributed_partitioned_window_smallint_range_matches_exact_rows() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-window-smallint-range-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let values = vec![
        Some(i16::MIN),
        Some(i16::MIN + 1),
        Some(0),
        Some(i16::MAX - 1),
        Some(i16::MAX),
        Some(i16::MAX),
        None,
        None,
        Some(i16::MIN),
        Some(i16::MIN + 1),
        Some(1),
        Some(i16::MAX - 2),
        Some(i16::MAX - 1),
        Some(i16::MAX),
        None,
        None,
    ];
    let input = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new("p", DataType::Utf8, false),
            Field::new("id", DataType::Int64, false),
            Field::new("x", DataType::Int16, true),
        ])),
        vec![
            Arc::new(StringArray::from_iter_values(
                (0..16).map(|i| if i < 8 { "a" } else { "b" }),
            )),
            Arc::new(Int64Array::from_iter_values(0..16)),
            Arc::new(Int16Array::from(values)),
        ],
    )
    .unwrap();
    let mut catalog = MemoryCatalog::new(
        "lake",
        StorageType::Local {
            base_path: directory.clone(),
        },
    )
    .with_schema("events");
    catalog
        .register_table(
            "events",
            write_directory(&directory, "range_smallint", &input, 3),
        )
        .unwrap();
    let mut manager = CatalogManager::new("lake", "events");
    manager.register_catalog(Box::new(catalog));
    let preceding = [1, 2, 1, 1, 3, 3, 2, 2, 1, 2, 1, 1, 2, 2, 2, 2];
    let following = [2, 1, 1, 3, 2, 2, 2, 2, 2, 1, 1, 2, 2, 1, 2, 2];
    for ascending in [true, false] {
        for nulls in ["FIRST", "LAST"] {
            for preceding_bound in [true, false] {
                let direction = if ascending { "ASC" } else { "DESC" };
                let bounds = if preceding_bound {
                    "1 PRECEDING AND CURRENT ROW"
                } else {
                    "CURRENT ROW AND 1 FOLLOWING"
                };
                let statement = format!(
                    "SELECT id, COUNT(*) OVER (PARTITION BY p ORDER BY x {direction} NULLS {nulls} RANGE BETWEEN {bounds}) AS n FROM range_smallint"
                );
                let plan = bound_plan(&statement, &manager);
                let graph = crate::planner::build_stage_graph(&statement, &plan, 3).unwrap();
                assert!(graph.exchanges.iter().any(|exchange| exchange.partitioning
                    == Partitioning::Hash {
                        columns: vec!["p".into()],
                        partition_count: 3,
                    }));
                let root = graph
                    .stages
                    .iter()
                    .find(|stage| stage.id == graph.root_stage)
                    .unwrap();
                assert_eq!(root.task_count, 3, "window must execute on three tasks");
                let counts = if ascending == preceding_bound {
                    &preceding
                } else {
                    &following
                };
                let mut exact = counts
                    .iter()
                    .enumerate()
                    .map(|(id, count)| format!("{id}\u{1f}{count}"))
                    .collect::<Vec<_>>();
                exact.sort();
                let pool =
                    QueryMemoryPool::new("distributed-window-smallint-range", 32 << 20).unwrap();
                let mut local =
                    crate::planner::plan_query_with_memory(&plan, &manager, &pool).unwrap();
                assert_eq!(
                    canonical_rows(&drain(local.operator.as_mut()), false),
                    exact,
                    "local: {statement}"
                );
                drop(local);
                assert_eq!(pool.snapshot().current_bytes, 0);
                let actual = execute_distributed(&statement, &plan, &manager, 3, &pool).unwrap();
                assert_eq!(
                    canonical_rows(&actual, false),
                    exact,
                    "distributed: {statement}"
                );
                assert_eq!(pool.snapshot().current_bytes, 0);
            }
        }
    }
    std::fs::remove_dir_all(directory).unwrap();
}

/// TINYINT RANGE boundaries widen before arithmetic, preserve NULL/duplicate
/// peers, and stay partition-local after a three-worker hash exchange.
#[test]
fn distributed_partitioned_window_tinyint_range_matches_exact_rows() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-window-tinyint-range-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let values = vec![
        Some(i8::MIN),
        Some(i8::MIN + 1),
        Some(0),
        Some(i8::MAX - 1),
        Some(i8::MAX),
        Some(i8::MAX),
        None,
        None,
        Some(i8::MIN),
        Some(i8::MIN + 1),
        Some(1),
        Some(i8::MAX - 2),
        Some(i8::MAX - 1),
        Some(i8::MAX),
        None,
        None,
    ];
    let input = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new("p", DataType::Utf8, false),
            Field::new("id", DataType::Int64, false),
            Field::new("x", DataType::Int8, true),
        ])),
        vec![
            Arc::new(StringArray::from_iter_values(
                (0..16).map(|i| if i < 8 { "a" } else { "b" }),
            )),
            Arc::new(Int64Array::from_iter_values(0..16)),
            Arc::new(Int8Array::from(values)),
        ],
    )
    .unwrap();
    let mut catalog = MemoryCatalog::new(
        "lake",
        StorageType::Local {
            base_path: directory.clone(),
        },
    )
    .with_schema("events");
    catalog
        .register_table(
            "events",
            write_directory(&directory, "range_tinyint", &input, 3),
        )
        .unwrap();
    let mut manager = CatalogManager::new("lake", "events");
    manager.register_catalog(Box::new(catalog));
    let preceding = [1, 2, 1, 1, 3, 3, 2, 2, 1, 2, 1, 1, 2, 2, 2, 2];
    let following = [2, 1, 1, 3, 2, 2, 2, 2, 2, 1, 1, 2, 2, 1, 2, 2];
    for ascending in [true, false] {
        for nulls in ["FIRST", "LAST"] {
            for preceding_bound in [true, false] {
                let direction = if ascending { "ASC" } else { "DESC" };
                let bounds = if preceding_bound {
                    "1 PRECEDING AND CURRENT ROW"
                } else {
                    "CURRENT ROW AND 1 FOLLOWING"
                };
                let statement = format!(
                    "SELECT id, COUNT(*) OVER (PARTITION BY p ORDER BY x {direction} NULLS {nulls} RANGE BETWEEN {bounds}) AS n FROM range_tinyint"
                );
                let plan = bound_plan(&statement, &manager);
                let graph = crate::planner::build_stage_graph(&statement, &plan, 3).unwrap();
                assert!(graph.exchanges.iter().any(|exchange| exchange.partitioning
                    == Partitioning::Hash {
                        columns: vec!["p".into()],
                        partition_count: 3,
                    }));
                let root = graph
                    .stages
                    .iter()
                    .find(|stage| stage.id == graph.root_stage)
                    .unwrap();
                assert_eq!(root.task_count, 3, "window must execute on three tasks");
                let counts = if ascending == preceding_bound {
                    &preceding
                } else {
                    &following
                };
                let mut exact = counts
                    .iter()
                    .enumerate()
                    .map(|(id, count)| format!("{id}\u{1f}{count}"))
                    .collect::<Vec<_>>();
                exact.sort();
                let pool =
                    QueryMemoryPool::new("distributed-window-tinyint-range", 32 << 20).unwrap();
                let mut local =
                    crate::planner::plan_query_with_memory(&plan, &manager, &pool).unwrap();
                assert_eq!(
                    canonical_rows(&drain(local.operator.as_mut()), false),
                    exact,
                    "local: {statement}"
                );
                drop(local);
                assert_eq!(pool.snapshot().current_bytes, 0);
                let actual = execute_distributed(&statement, &plan, &manager, 3, &pool).unwrap();
                assert_eq!(
                    canonical_rows(&actual, false),
                    exact,
                    "distributed: {statement}"
                );
                assert_eq!(pool.snapshot().current_bytes, 0);
            }
        }
    }
    std::fs::remove_dir_all(directory).unwrap();
}

/// Decimal RANGE offsets retain scaled integer precision, including adjacent
/// precision-38 values and NULL peers after a three-worker hash exchange.
#[test]
fn distributed_partitioned_window_decimal_range_matches_exact_rows() {
    for (precision, scale) in [(38, 6), (20, 2)] {
        let directory = std::env::temp_dir().join(format!(
            "kaveon-window-decimal-range-{precision}-{scale}-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let unit = 10_i128.pow(scale as u32);
        let large = 10_i128.pow(u32::from(precision) - 1);
        let a = [
            Some(-large - unit - 1),
            Some(-large - unit),
            Some(-large),
            Some(-large),
            Some(-large + 1),
            Some(0),
            Some(large - 1),
            Some(large),
            Some(large + unit),
            Some(large + unit + 1),
            None,
            None,
        ];
        let b = [
            Some(-unit - 1),
            Some(-unit),
            Some(0),
            Some(0),
            Some(1),
            Some(3 * unit),
            Some(5 * unit - 1),
            Some(5 * unit),
            Some(6 * unit),
            Some(6 * unit + 1),
            None,
            None,
        ];
        // Interleave the partitions so every scan file contributes to both.
        let input = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("p", DataType::Utf8, false),
                Field::new("id", DataType::Int64, false),
                Field::new("x", DataType::Decimal128(precision, scale), true),
            ])),
            vec![
                Arc::new(StringArray::from_iter_values(
                    (0..24).map(|id| if id % 2 == 0 { "a" } else { "b" }),
                )),
                Arc::new(Int64Array::from_iter_values(0..24)),
                Arc::new(
                    Decimal128Array::from_iter(a.into_iter().zip(b).flat_map(|(a, b)| [a, b]))
                        .with_precision_and_scale(precision, scale)
                        .unwrap(),
                ),
            ],
        )
        .unwrap();
        let mut catalog = MemoryCatalog::new(
            "lake",
            StorageType::Local {
                base_path: directory.clone(),
            },
        )
        .with_schema("events");
        catalog
            .register_table(
                "events",
                write_directory(&directory, "range_decimal", &input, 3),
            )
            .unwrap();
        let mut manager = CatalogManager::new("lake", "events");
        manager.register_catalog(Box::new(catalog));
        // Independently specified counts in the original per-partition order.
        // A one-unit boundary includes x +/- unit, but excludes its neighbor
        // one unscaled integer beyond it, even when f64 would round them alike.
        let preceding = [1, 2, 3, 3, 3, 1, 1, 2, 2, 2, 2, 2];
        let following = [2, 3, 3, 3, 1, 1, 2, 2, 2, 1, 2, 2];
        let surrounding = [2, 4, 4, 4, 3, 1, 2, 3, 3, 2, 2, 2];
        for ascending in [true, false] {
            for nulls in ["FIRST", "LAST"] {
                for (bounds, counts) in [
                    (
                        "1 PRECEDING AND CURRENT ROW",
                        if ascending { &preceding } else { &following },
                    ),
                    (
                        "CURRENT ROW AND 1 FOLLOWING",
                        if ascending { &following } else { &preceding },
                    ),
                    ("1 PRECEDING AND 1 FOLLOWING", &surrounding),
                ] {
                    let direction = if ascending { "ASC" } else { "DESC" };
                    let statement = format!(
                        "SELECT id, COUNT(*) OVER (PARTITION BY p ORDER BY x {direction} NULLS {nulls} RANGE BETWEEN {bounds}) AS n FROM range_decimal"
                    );
                    let plan = bound_plan(&statement, &manager);
                    let graph = crate::planner::build_stage_graph(&statement, &plan, 3).unwrap();
                    assert!(graph.exchanges.iter().any(|exchange| exchange.partitioning
                        == Partitioning::Hash {
                            columns: vec!["p".into()],
                            partition_count: 3,
                        }));
                    let root = graph
                        .stages
                        .iter()
                        .find(|stage| stage.id == graph.root_stage)
                        .unwrap();
                    assert_eq!(root.task_count, 3, "window must execute on three tasks");
                    let mut exact = (0..24)
                        .map(|id| format!("{id}\u{1f}{}", counts[id / 2]))
                        .collect::<Vec<_>>();
                    exact.sort();
                    let pool =
                        QueryMemoryPool::new("distributed-window-decimal-range", 32 << 20).unwrap();
                    let mut local =
                        crate::planner::plan_query_with_memory(&plan, &manager, &pool).unwrap();
                    assert_eq!(
                        canonical_rows(&drain(local.operator.as_mut()), false),
                        exact,
                        "local DECIMAL({precision},{scale}): {statement}"
                    );
                    drop(local);
                    assert_eq!(pool.snapshot().current_bytes, 0);
                    let actual =
                        execute_distributed(&statement, &plan, &manager, 3, &pool).unwrap();
                    assert_eq!(
                        canonical_rows(&actual, false),
                        exact,
                        "distributed DECIMAL({precision},{scale}): {statement}"
                    );
                    assert_eq!(pool.snapshot().current_bytes, 0);
                }
            }
        }
        std::fs::remove_dir_all(directory).unwrap();
    }
}

/// An unpartitioned value window must apply IGNORE NULLS across the global
/// ordering, rather than independently inside each worker's input fragment.
#[test]
fn distributed_unpartitioned_first_value_ignore_nulls_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-window-global-first-ignore-nulls-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT country, user_id, actions, FIRST_VALUE(industry) IGNORE NULLS OVER (ORDER BY actions, user_id) AS first_industry FROM events WHERE event_date = '2026-07-04' ORDER BY actions, user_id LIMIT 18";
    let plan = bound_plan(statement, &manager);
    let pool =
        QueryMemoryPool::new("distributed-window-global-first-ignore-nulls", 256 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(actual.len(), 18);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// LEAD with a skip count and a literal default must look ahead in the
/// globally ordered, NULL-filtered stream after distributed window merge.
#[test]
fn distributed_unpartitioned_lead_ignore_nulls_with_default_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-window-global-lead-ignore-nulls-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT input_id, actions, LEAD(industry, 2, 'missing') IGNORE NULLS OVER (ORDER BY actions, input_id) AS next_industry FROM (VALUES (1, 1, CAST('alpha' AS VARCHAR)), (2, 2, CAST(NULL AS VARCHAR)), (3, 3, CAST(NULL AS VARCHAR))) AS input(input_id, actions, industry) ORDER BY actions, input_id";
    let plan = bound_plan(statement, &manager);
    let pool =
        QueryMemoryPool::new("distributed-window-global-lead-ignore-nulls", 256 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(actual.len(), 3);
    assert!(actual.iter().any(|row| row.ends_with("missing")));
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn the_differential_sweep_matches_across_parquet_encodings_and_execution_paths() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-differential-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let events = events();
    let users = users();
    let mut catalog = MemoryCatalog::new(
        "lake",
        StorageType::Local {
            base_path: PathBuf::from(&directory),
        },
    )
    .with_schema("events");
    for (file, columns, dictionary) in [
        ("events_dictionary.parquet", &events, true),
        ("events_plain.parquet", &events, false),
        ("users.parquet", &users, true),
    ] {
        let meta = write(&directory, file, &batch(columns, dictionary));
        catalog.register_table("events", meta).unwrap();
    }
    let parts = write_directory(&directory, "events_parts", &batch(&events, false), 3);
    catalog.register_table("events", parts).unwrap();
    let partition_keys = ["region", "industry"];
    let partitioned = write_partitioned(
        &directory,
        "events_partitioned",
        &batch(&events, false),
        &partition_keys,
    );
    assert_eq!(
        partitioned
            .arrow_schema
            .fields()
            .iter()
            .rev()
            .take(2)
            .map(|field| field.name().as_str())
            .collect::<Vec<_>>(),
        ["industry", "region"]
    );
    catalog.register_table("events", partitioned).unwrap();
    let hive_order = write(
        &directory,
        "events_hive_order.parquet",
        &keys_last(&batch(&events, false), &partition_keys),
    );
    catalog.register_table("events", hive_order).unwrap();
    let clustered = write_clustered(
        &directory,
        "events_clustered",
        &batch(&events, false),
        &["country", "event_date"],
        &["user_id"],
    );
    catalog.register_table("events", clustered).unwrap();
    let mut manager = CatalogManager::new("lake", "events");
    manager.register_catalog(Box::new(catalog));

    let optimized_as = |statement: &str, approximate: bool| -> LogicalPlan {
        let mut plan = if statement
            .to_ascii_uppercase()
            .contains("APPROX_MOST_FREQUENT(")
        {
            kaveon_sql::logical_plan::trino_logical_plan(
                statement,
                &[],
                &std::collections::HashMap::new(),
                false,
            )
        } else if approximate {
            kaveon_sql::logical_plan::sql_to_logical_plan_for_binder_approximate(statement)
        } else {
            kaveon_sql::logical_plan::sql_to_logical_plan_for_binder(statement)
        }
        .unwrap();
        crate::planner::qualify_tables(&mut plan, "lake", "events");
        let plan = kaveon_optim::binder::bind(plan, &manager)
            .unwrap_or_else(|error| panic!("{statement}: {error}"));
        let plan = kaveon_optim::rules::push_filter_down(plan);
        kaveon_optim::rules::push_projection_down(plan)
    };
    let optimized = |statement: &str| optimized_as(statement, false);
    let local = |statement: &str, ordered: bool| -> Vec<String> {
        let plan = optimized(statement);
        let pool = QueryMemoryPool::new("differential", 256 * 1024 * 1024).unwrap();
        let mut planned = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
            .unwrap_or_else(|error| panic!("{statement}: {error}"));
        let rows = canonical_rows(&drain(planned.operator.as_mut()), ordered);
        drop(planned);
        assert_eq!(
            pool.snapshot().current_bytes,
            0,
            "{statement} leaked reservations"
        );
        rows
    };
    let distributed = |statement: &str, ordered: bool| -> Vec<String> {
        let plan = optimized(statement);
        let pool = QueryMemoryPool::new("differential-distributed", 256 * 1024 * 1024).unwrap();
        let batches = execute_distributed("differential", &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} (distributed): {error}"));
        assert_eq!(
            pool.snapshot().current_bytes,
            0,
            "{statement} (distributed) leaked reservations"
        );
        canonical_rows(&batches, ordered)
    };
    let mut mismatches = Vec::new();
    let cases = CASES
        .iter()
        .map(|(name, template, ordered)| (*name, *template, *ordered, 0.0))
        .chain(APPROXIMATE_CASES.iter().copied())
        .collect::<Vec<_>>();
    let only_case = std::env::var("KAVEON_DIFF_ONLY").ok();
    for (name, template, ordered, tolerance) in &cases {
        if only_case
            .as_deref()
            .is_some_and(|selected| selected != *name)
        {
            continue;
        }
        let statement = |table: &str| template.replace("{T}", table).replace("{U}", "users");
        let dictionary = local(&statement("events_dictionary"), *ordered);
        let plain = local(&statement("events_plain"), *ordered);
        let parts = local(&statement("events_parts"), *ordered);
        let clustered = local(&statement("events_clustered"), *ordered);
        let fragments = distributed(&statement("events_dictionary"), *ordered);
        let partitioned = local(&statement("events_partitioned"), *ordered);
        let hive_order = local(&statement("events_hive_order"), *ordered);
        let partitioned_fragments = distributed(&statement("events_partitioned"), *ordered);
        let clustered_fragments = distributed(&statement("events_clustered"), *ordered);
        assert!(!dictionary.is_empty(), "{name} returned no rows");
        if rows_differ(&dictionary, &plain, *tolerance) {
            mismatches.push(format!(
                "{name}: dictionary {:?} versus plain {:?}",
                dictionary.iter().take(3).collect::<Vec<_>>(),
                plain.iter().take(3).collect::<Vec<_>>()
            ));
        }
        if rows_differ(&parts, &plain, *tolerance) {
            mismatches.push(format!(
                "{name}: directory of three files {:?} versus one file {:?}",
                parts.iter().take(3).collect::<Vec<_>>(),
                plain.iter().take(3).collect::<Vec<_>>()
            ));
        }
        if rows_differ(&clustered, &plain, *tolerance) {
            mismatches.push(format!(
                "{name}: clustered layout {:?} versus one file {:?}",
                clustered.iter().take(3).collect::<Vec<_>>(),
                plain.iter().take(3).collect::<Vec<_>>()
            ));
        }
        if rows_differ(&dictionary, &fragments, *tolerance) {
            mismatches.push(format!(
                "{name}: local {:?} versus distributed {:?}",
                dictionary.iter().take(3).collect::<Vec<_>>(),
                fragments.iter().take(3).collect::<Vec<_>>()
            ));
        }
        if rows_differ(&partitioned, &hive_order, *tolerance) {
            mismatches.push(format!(
                "{name}: partitioned directory {:?} versus one file in its column order {:?}",
                partitioned.iter().take(3).collect::<Vec<_>>(),
                hive_order.iter().take(3).collect::<Vec<_>>()
            ));
        }
        if rows_differ(&partitioned, &partitioned_fragments, *tolerance) {
            mismatches.push(format!(
                "{name}: partitioned directory local {:?} versus distributed {:?}",
                partitioned.iter().take(3).collect::<Vec<_>>(),
                partitioned_fragments.iter().take(3).collect::<Vec<_>>()
            ));
        }
        if rows_differ(&clustered, &clustered_fragments, *tolerance) {
            mismatches.push(format!(
                "{name}: clustered layout local {:?} versus distributed {:?}",
                clustered.iter().take(3).collect::<Vec<_>>(),
                clustered_fragments.iter().take(3).collect::<Vec<_>>()
            ));
        }
    }
    // The `approximate` setting: a plain COUNT(DISTINCT) rewritten to a
    // sketch answers what APPROX_COUNT_DISTINCT answers, under COUNT's
    // output name, on both paths.
    {
        let sql = "SELECT region, COUNT(DISTINCT user_id) AS u, COUNT(DISTINCT country) FROM events_dictionary GROUP BY region ORDER BY region";
        let approx_sql = "SELECT region, APPROX_COUNT_DISTINCT(user_id) AS u, APPROX_COUNT_DISTINCT(country) FROM events_dictionary GROUP BY region ORDER BY region";
        let plan = optimized_as(sql, true);
        assert_eq!(plan.aggregates().len(), 2);
        assert!(
            plan.aggregates()
                .iter()
                .all(|aggregate| aggregate.is_approximate())
        );
        let pool = QueryMemoryPool::new("differential-approximate", 256 * 1024 * 1024).unwrap();
        let mut planned = crate::planner::plan_query_with_memory(&plan, &manager, &pool).unwrap();
        assert_eq!(
            planned
                .operator
                .schema()
                .fields()
                .iter()
                .map(|field| field.name().as_str())
                .collect::<Vec<_>>(),
            ["region", "u", "count_country"]
        );
        let rewritten = canonical_rows(&drain(planned.operator.as_mut()), true);
        drop(planned);
        assert_eq!(rewritten, local(approx_sql, true));
        let batches =
            execute_distributed("differential-approximate", &plan, &manager, 2, &pool).unwrap();
        assert_eq!(canonical_rows(&batches, true), rewritten);
        assert_eq!(pool.snapshot().current_bytes, 0);
        // Exact and approximate counts of 900 users agree within the
        // sketch's standard error, and the sketch is not the exact count.
        let exact = local(sql, true);
        let error = kaveon_core::HllSketch::default_precision().standard_error();
        assert!(rows_differ(&exact, &rewritten, 0.0));
        assert!(!rows_differ(&exact, &rewritten, 3.0 * error));
    }
    let _ = std::fs::remove_dir_all(&directory);
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

/// A directory table of `id` files — one file per entry of `files`, each
/// holding that many consecutive ids from where the previous ended, in
/// row groups of 4 096 — registered as `lake.events.ids`.
fn ids_directory_catalog(
    directory: &std::path::Path,
    files: &[usize],
) -> (CatalogManager, Vec<i64>) {
    let table = directory.join("ids");
    std::fs::create_dir_all(&table).unwrap();
    let mut next = 0_i64;
    let mut all = Vec::new();
    for (index, rows) in files.iter().enumerate() {
        let ids = (next..next + *rows as i64).collect::<Vec<_>>();
        next += *rows as i64;
        all.extend(ids.iter().copied());
        write(
            &table,
            &format!("part-{index:05}.parquet"),
            &ids_batch(&ids),
        );
    }
    let schema = kaveon_storage::ParquetReader::new(&table)
        .metadata()
        .unwrap()
        .schema;
    let mut catalog = MemoryCatalog::new(
        "lake",
        StorageType::Local {
            base_path: PathBuf::from(directory),
        },
    )
    .with_schema("events");
    catalog
        .register_table(
            "events",
            TableMeta {
                name: "ids".to_owned(),
                arrow_schema: schema,
                location: "ids".to_owned(),
                access: AccessPattern::Shortcut,
                format: DataFormat::Parquet,
            },
        )
        .unwrap();
    let mut manager = CatalogManager::new("lake", "events");
    manager.register_catalog(Box::new(catalog));
    (manager, all)
}

fn ids_batch(ids: &[i64]) -> RecordBatch {
    RecordBatch::try_new(
        Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)])),
        vec![Arc::new(Int64Array::from(ids.to_vec())) as ArrayRef],
    )
    .unwrap()
}

/// The scan listing the one scan fragment of `fragments` carries.
fn scan_listing(
    fragments: &BTreeMap<StageId, kaveon_core::ExecutableFragment>,
) -> kaveon_core::ScanListing {
    fragments
        .values()
        .flat_map(|fragment| &fragment.nodes)
        .find_map(|node| match &node.operator {
            kaveon_core::FragmentOperator::Scan(scan) => scan.listing.clone(),
            _ => None,
        })
        .expect("the scan carries its listing")
}

fn ids_of(batches: &[RecordBatch]) -> Vec<i64> {
    let mut ids = batches
        .iter()
        .flat_map(|batch| {
            batch
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap()
                .values()
                .to_vec()
        })
        .collect::<Vec<_>>();
    ids.sort_unstable();
    ids
}

/// The listing travels with the plan: the fragment carries the
/// coordinator's listing assigned to the two scan partitions, every task
/// reads exactly its files — a file added after planning is read by no
/// task, and the three files are opened three times in all — and the
/// rows are the planned table's. Without the listing (a fragment of the
/// previous wire version) the tasks list for themselves and read the
/// added file too.
#[test]
fn the_listing_travels_with_the_plan() {
    let directory = std::env::temp_dir().join(format!("kaveon-listing-{}", uuid::Uuid::new_v4()));
    let (manager, planned) = ids_directory_catalog(&directory, &[300, 300, 300]);
    let pool = QueryMemoryPool::new("listing", 64 * 1024 * 1024).unwrap();
    let statement = "SELECT id FROM ids WHERE id >= 0";
    let plan = bound_plan(statement, &manager);
    let graph = crate::planner::build_stage_graph("listing", &plan, 2).unwrap();
    let fragments =
        crate::planner::build_executable_fragments("listing", &plan, &manager, 2).unwrap();
    let listing = scan_listing(&fragments);
    assert_eq!(listing.source.files, 3);
    assert_eq!(listing.files_pruned_by_partition, 0);
    assert_eq!(listing.files_skipped, 0);
    assert!(listing.partition_columns.is_empty());
    let assignment = listing.assignment.as_ref().expect("the files are assigned");
    assert_eq!(assignment.partitions.len(), 2);
    assert_eq!(assignment.first.path, "part-00000.parquet");
    let mut assigned = assignment
        .partitions
        .iter()
        .flatten()
        .map(|file| file.path.clone())
        .collect::<Vec<_>>();
    assigned.sort();
    assert_eq!(
        assigned,
        [
            "part-00000.parquet",
            "part-00001.parquet",
            "part-00002.parquet"
        ],
        "every file is read by exactly one task: {assignment:?}"
    );
    // Three equal files over two partitions: one is split by row group,
    // and with one row group only one partition receives it.
    assert!(
        assignment
            .partitions
            .iter()
            .flatten()
            .all(|file| file.row_groups.as_ref().is_none_or(|groups| groups == &[0])),
        "{assignment:?}"
    );

    // A file lands after planning.
    write(
        &directory.join("ids"),
        "part-00003.parquet",
        &ids_batch(&(900..1200).collect::<Vec<_>>()),
    );
    let run = execute_fragments(&graph, &fragments, &manager, &pool).unwrap();
    assert_eq!(ids_of(&run.batches), planned);
    let opened = run
        .scan_metrics
        .iter()
        .map(|metrics| metrics.snapshot().files_opened)
        .sum::<u64>();
    assert_eq!(opened, 3, "each file once");
    let considered = run
        .scan_metrics
        .iter()
        .map(|metrics| metrics.snapshot().files_considered)
        .sum::<u64>();
    assert_eq!(considered, 3);

    // The previous wire version: no listing, the tasks list now.
    let older = fragments
        .iter()
        .map(|(stage, fragment)| {
            let mut json = serde_json::to_value(fragment).unwrap();
            json["version"] = serde_json::json!(kaveon_core::OLDEST_EXECUTABLE_FRAGMENT_VERSION);
            for node in json["nodes"].as_array_mut().unwrap() {
                if let Some(operator) = node["operator"].as_object_mut() {
                    operator.remove("listing");
                }
            }
            (*stage, serde_json::from_value(json).unwrap())
        })
        .collect::<BTreeMap<StageId, kaveon_core::ExecutableFragment>>();
    assert!(scan_listing_absent(&older));
    let run = execute_fragments(&graph, &older, &manager, &pool).unwrap();
    assert_eq!(ids_of(&run.batches), (0..1200).collect::<Vec<_>>());
    let _ = std::fs::remove_dir_all(&directory);
}

fn scan_listing_absent(fragments: &BTreeMap<StageId, kaveon_core::ExecutableFragment>) -> bool {
    fragments
        .values()
        .flat_map(|fragment| &fragment.nodes)
        .all(|node| match &node.operator {
            kaveon_core::FragmentOperator::Scan(scan) => scan.listing.is_none(),
            _ => true,
        })
}

/// One large file beside two small ones is split by row group across the
/// two partitions: the fragment carries each task's row groups, they are
/// disjoint and together the whole file, and the rows come back once.
#[test]
fn a_split_file_travels_as_row_groups() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-listing-split-{}", uuid::Uuid::new_v4()));
    let (manager, planned) = ids_directory_catalog(&directory, &[20_000, 100, 100]);
    let pool = QueryMemoryPool::new("listing-split", 64 * 1024 * 1024).unwrap();
    let plan = bound_plan("SELECT id FROM ids", &manager);
    let graph = crate::planner::build_stage_graph("split", &plan, 2).unwrap();
    let fragments =
        crate::planner::build_executable_fragments("split", &plan, &manager, 2).unwrap();
    let listing = scan_listing(&fragments);
    let assignment = listing.assignment.as_ref().unwrap();
    let large = |partition: usize| {
        assignment.partitions[partition]
            .iter()
            .find(|file| file.path == "part-00000.parquet")
            .and_then(|file| file.row_groups.clone())
            .expect("the large file is split")
    };
    let (first, second) = (large(0), large(1));
    assert_eq!(first, [0, 2, 4]);
    assert_eq!(second, [1, 3]);
    for partition in &assignment.partitions {
        assert_eq!(partition.len(), 2, "{partition:?}");
    }
    let run = execute_fragments(&graph, &fragments, &manager, &pool).unwrap();
    assert_eq!(ids_of(&run.batches), planned);
    let opened = run
        .scan_metrics
        .iter()
        .map(|metrics| metrics.snapshot().files_opened)
        .sum::<u64>();
    assert_eq!(opened, 4, "the split file is opened by both tasks");
    let selected = run
        .scan_metrics
        .iter()
        .map(|metrics| metrics.snapshot().row_groups_selected)
        .sum::<u64>();
    assert_eq!(selected, 7);
    let _ = std::fs::remove_dir_all(&directory);
}

/// A listing over the fragment listing limit travels as its digest: each
/// task lists the location itself and reads at that listing when it is
/// the coordinator's; a file added after planning fails the task with the
/// two counts.
#[test]
fn a_listing_over_the_limit_travels_as_its_digest() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-listing-digest-{}", uuid::Uuid::new_v4()));
    let (manager, planned) = ids_directory_catalog(&directory, &[300, 300, 300]);
    let pool = QueryMemoryPool::new("listing-digest", 64 * 1024 * 1024).unwrap();
    let plan = bound_plan("SELECT id FROM ids WHERE id < 5000", &manager);
    let graph = crate::planner::build_stage_graph("digest", &plan, 2).unwrap();
    let fragments = crate::planner::build_executable_fragments_with_options(
        "digest",
        &plan,
        &manager,
        2,
        &crate::planner::SourcePins::default(),
        &crate::planner::FragmentBuildOptions {
            listing_max_files: 2,
        },
    )
    .unwrap();
    let listing = scan_listing(&fragments);
    assert!(listing.assignment.is_none());
    assert_eq!(listing.source.files, 3);
    assert_eq!(listing.source.sha256.len(), 64);
    let run = execute_fragments(&graph, &fragments, &manager, &pool).unwrap();
    assert_eq!(ids_of(&run.batches), planned);

    write(
        &directory.join("ids"),
        "part-00003.parquet",
        &ids_batch(&(900..1200).collect::<Vec<_>>()),
    );
    let error = execute_fragments(&graph, &fragments, &manager, &pool)
        .err()
        .expect("a changed listing fails the task")
        .to_string();
    assert!(
        error.contains("lists 4 files on this node where the coordinator listed 3")
            && error.contains("1 more"),
        "{error}"
    );
    let _ = std::fs::remove_dir_all(&directory);
}

/// The events file as a one-table catalog for a targeted differential.
fn events_catalog(directory: &std::path::Path) -> CatalogManager {
    std::fs::create_dir_all(directory).unwrap();
    let mut catalog = MemoryCatalog::new(
        "lake",
        StorageType::Local {
            base_path: PathBuf::from(directory),
        },
    )
    .with_schema("events");
    let meta = write(directory, "events.parquet", &batch(&events(), true));
    catalog.register_table("events", meta).unwrap();
    let users_meta = write(directory, "users.parquet", &batch(&users(), true));
    catalog.register_table("events", users_meta).unwrap();
    let timestamp_values = Columns {
        names: vec![
            "user_id",
            "value",
            "style_0",
            "style_1",
            "style_23",
            "style_102",
            "style_103",
            "style_104",
            "style_105",
            "style_106",
            "style_107",
            "style_113",
            "style_110",
            "style_111",
            "style_112",
        ],
        text: BTreeMap::from([
            (
                "value",
                vec![
                    Some("2024-12-31T23:59:59.123".into()),
                    Some("12/31/2024".into()),
                    Some("2024-12-30 12:00:00.123".into()),
                    Some("not-a-timestamp".into()),
                    None,
                ],
            ),
            ("style_0", vec![Some("Dec 31, 2024".into()); 5]),
            ("style_1", vec![Some("12/31/2024".into()); 5]),
            ("style_23", vec![Some("2024-12-30".into()); 5]),
            ("style_102", vec![Some("2024.12.30".into()); 5]),
            ("style_103", vec![Some("31/12/2024".into()); 5]),
            ("style_104", vec![Some("30.12.2024".into()); 5]),
            ("style_105", vec![Some("30-12-2024".into()); 5]),
            ("style_106", vec![Some("30 Dec 2024".into()); 5]),
            ("style_107", vec![Some("Dec 30, 2024".into()); 5]),
            (
                "style_113",
                vec![Some("30 Dec 2024 12:00:00:123".into()); 5],
            ),
            ("style_110", vec![Some("12-30-2024".into()); 5]),
            ("style_111", vec![Some("2024/12/30".into()); 5]),
            ("style_112", vec![Some("20241230".into()); 5]),
        ]),
        ints: BTreeMap::from([("user_id", vec![1, 2, 3, 4, 5])]),
        dates: Vec::new(),
    };
    let timestamp_meta = write(
        directory,
        "timestamp_events.parquet",
        &batch(&timestamp_values, true),
    );
    catalog.register_table("events", timestamp_meta).unwrap();
    let mut manager = CatalogManager::new("lake", "events");
    manager.register_catalog(Box::new(catalog));
    manager
}

fn bound_plan(statement: &str, manager: &CatalogManager) -> LogicalPlan {
    let mut plan = kaveon_sql::logical_plan::sql_to_logical_plan_for_binder(statement).unwrap();
    crate::planner::qualify_tables(&mut plan, "lake", "events");
    let plan = kaveon_optim::binder::bind(plan, manager)
        .unwrap_or_else(|error| panic!("{statement}: {error}"));
    let plan = kaveon_optim::rules::push_filter_down(plan);
    kaveon_optim::rules::push_projection_down(plan)
}

/// Local runtime golden subset for selected T-SQL/Fabric-like shapes.
/// These expected schemas and rows qualify Kaveon's own implementation only;
/// they are not evidence of parity with a live Fabric Warehouse.
#[test]
fn trino_real_non_finite_literals_preserve_ieee_values_and_wire_results() {
    let directory =
        std::env::temp_dir().join(format!("trino-real-non-finite-{}", uuid::Uuid::new_v4()));
    let manager = events_catalog(&directory);
    let statement = "SELECT CAST('NaN' AS REAL) AS not_a_number, CAST('Infinity' AS REAL) AS positive_infinity, CAST('-Infinity' AS REAL) AS negative_infinity";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("trino-real-non-finite", 16 << 20).unwrap();

    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("local REAL non-finite query: {error}"));
    let local = drain(local.operator.as_mut());
    let distributed = execute_distributed(statement, &plan, &manager, 3, &pool)
        .unwrap_or_else(|error| panic!("three-worker REAL non-finite query: {error}"));

    let expected_schema = vec![
        ("not_a_number", DataType::Float32),
        ("positive_infinity", DataType::Float32),
        ("negative_infinity", DataType::Float32),
    ];
    let expected_wire = vec![vec![
        serde_json::json!("NaN"),
        serde_json::json!("Infinity"),
        serde_json::json!("-Infinity"),
    ]];

    for (path, batches) in [("local", &local), ("three-worker", &distributed)] {
        let schema = batches
            .first()
            .expect("the scalar query returns a row")
            .schema();
        let fields = schema
            .fields()
            .iter()
            .map(|field| (field.name().as_str(), field.data_type().clone()))
            .collect::<Vec<_>>();
        assert_eq!(fields, expected_schema, "{path} REAL result schema");

        let wire = crate::api::batches_to_json(batches);
        assert_eq!(wire, expected_wire, "{path} Trino JSON result values");

        let value = |column| {
            batches[0]
                .column(column)
                .as_primitive::<arrow::datatypes::Float32Type>()
                .value(0)
        };
        assert!(value(0).is_nan(), "{path} NaN literal");
        assert_eq!(value(1), f32::INFINITY, "{path} positive infinity");
        assert_eq!(value(2), f32::NEG_INFINITY, "{path} negative infinity");
    }
    assert_eq!(pool.snapshot().current_bytes, 0);
}

#[test]
fn tsql_runtime_golden_local_semantics_not_fabric_reference() {
    struct GoldenCase {
        name: &'static str,
        sql: &'static str,
        schema: Vec<(&'static str, DataType)>,
        rows: Vec<&'static str>,
        ordered: bool,
    }

    let cases = [
        GoldenCase {
            name: "logical_bit_fields",
            sql: "SELECT BIT_COUNT(CAST(-1 AS INTEGER)) AS n, GET_BIT(CAST(4 AS INTEGER),2) AS flag, SET_BIT(CAST(0 AS INTEGER),3) AS raised, SET_BIT(CAST(7 AS INTEGER),1,0) AS cleared, LEFT_SHIFT(CAST(8 AS INTEGER),-1) AS reverse_shift, RIGHT_SHIFT(CAST(-1 AS INTEGER),1) AS shifted",
            schema: vec![
                ("n", DataType::Int64),
                ("flag", DataType::Boolean),
                ("raised", DataType::Int32),
                ("cleared", DataType::Int32),
                ("reverse_shift", DataType::Int32),
                ("shifted", DataType::Int32),
            ],
            rows: vec!["32\u{1f}true\u{1f}8\u{1f}5\u{1f}4\u{1f}2147483647"],
            ordered: true,
        },
        GoldenCase {
            name: "null_text_isnull",
            sql: "SELECT ISNULL(CAST(NULL AS VARCHAR), 'fallback') AS value",
            schema: vec![("value", DataType::Utf8)],
            rows: vec!["fallback"],
            ordered: true,
        },
        GoldenCase {
            name: "try_convert_invalid_integer",
            sql: "SELECT TRY_CONVERT(INTEGER, 'not-a-number') AS parsed",
            schema: vec![("parsed", DataType::Int32)],
            rows: vec!["NULL"],
            ordered: true,
        },
        GoldenCase {
            name: "try_convert_decimal_rounding_and_overflow",
            sql: "SELECT value, TRY_CONVERT(DECIMAL(5,2), value) AS parsed FROM (VALUES ('1.005'), ('-1.005'), ('2.675'), ('999.995'), ('bad'), (NULL)) AS t(value) ORDER BY value NULLS FIRST",
            schema: vec![
                ("value", DataType::Utf8),
                ("parsed", DataType::Decimal128(5, 2)),
            ],
            rows: vec![
                "NULL\u{1f}NULL",
                "-1.005\u{1f}-1.01",
                "1.005\u{1f}1.01",
                "2.675\u{1f}2.68",
                "999.995\u{1f}NULL",
                "bad\u{1f}NULL",
            ],
            ordered: true,
        },
        GoldenCase {
            name: "convert_us_date_style_101",
            sql: "SELECT CONVERT(DATE, '12/31/2024', 101) AS parsed_date",
            schema: vec![("parsed_date", DataType::Date32)],
            rows: vec!["2024-12-31"],
            ordered: true,
        },
        GoldenCase {
            name: "datepart_leap_day",
            sql: "SELECT DATEPART(yyyy, event_date) AS yr, DATEPART(dy, event_date) AS day_of_year FROM events ORDER BY event_date LIMIT 1",
            schema: vec![("yr", DataType::Int64), ("day_of_year", DataType::Int64)],
            rows: vec!["2026\u{1f}182"],
            ordered: true,
        },
        GoldenCase {
            name: "date_bucket_quarter",
            sql: "SELECT DATE_BUCKET(month, 3, event_date) AS bucket FROM events ORDER BY event_date LIMIT 1",
            schema: vec![("bucket", DataType::Date32)],
            rows: vec!["2026-07-01"],
            ordered: true,
        },
        GoldenCase {
            name: "string_split_ordinal",
            sql: "SELECT value, ordinal FROM STRING_SPLIT('alpha,beta,gamma', ',', 1) AS parts(value, ordinal) ORDER BY ordinal",
            schema: vec![("value", DataType::Utf8), ("ordinal", DataType::Int64)],
            rows: vec!["alpha\u{1f}1", "beta\u{1f}2", "gamma\u{1f}3"],
            ordered: true,
        },
        GoldenCase {
            name: "group_by_rollup",
            sql: "SELECT region, GROUPING(region) AS is_total, COUNT(*) AS n FROM (VALUES ('east'), ('west'), ('east')) AS t(region) GROUP BY ROLLUP(region) ORDER BY is_total, region",
            schema: vec![
                ("region", DataType::Utf8),
                ("is_total", DataType::Int32),
                ("n", DataType::Int64),
            ],
            rows: vec![
                "east\u{1f}0\u{1f}2",
                "west\u{1f}0\u{1f}1",
                "NULL\u{1f}1\u{1f}3",
            ],
            ordered: true,
        },
        GoldenCase {
            name: "row_number_window",
            sql: "SELECT value, ROW_NUMBER() OVER (ORDER BY value) AS row_num FROM (VALUES (3), (1), (2)) AS t(value) ORDER BY row_num",
            schema: vec![("value", DataType::Int64), ("row_num", DataType::Int64)],
            rows: vec!["1\u{1f}1", "2\u{1f}2", "3\u{1f}3"],
            ordered: true,
        },
        GoldenCase {
            name: "percentile_cont_median",
            sql: "SELECT PERCENTILE_CONT(0.5) WITHIN GROUP (ORDER BY value) OVER () AS median FROM (VALUES (1), (2), (3), (4)) AS t(value)",
            schema: vec![("median", DataType::Float64)],
            rows: vec!["2.5", "2.5", "2.5", "2.5"],
            ordered: false,
        },
    ];

    let directory = std::env::temp_dir().join(format!(
        "tsql-runtime-golden-local-{}",
        uuid::Uuid::new_v4()
    ));
    let manager = events_catalog(&directory);
    let pool = QueryMemoryPool::new("tsql-runtime-golden-local", 64 << 20).unwrap();
    for case in cases {
        let plan = bound_plan(case.sql, &manager);
        let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
            .unwrap_or_else(|error| panic!("{} local plan: {error}", case.name));
        let local_batches = drain(local.operator.as_mut());
        drop(local);
        let distributed = execute_distributed(case.sql, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{} three-worker run: {error}", case.name));
        for (path, batches) in [("local", &local_batches), ("three-worker", &distributed)] {
            let fields = batches
                .first()
                .map(|batch| {
                    batch
                        .schema()
                        .fields()
                        .iter()
                        .map(|field| (field.name().clone(), field.data_type().clone()))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let expected_schema = case
                .schema
                .iter()
                .map(|(name, data_type)| ((*name).to_owned(), data_type.clone()))
                .collect::<Vec<_>>();
            assert_eq!(
                fields, expected_schema,
                "{} {path} output schema",
                case.name
            );
            assert_eq!(
                canonical_rows(batches, case.ordered),
                case.rows,
                "{} {path} canonical rows",
                case.name
            );
        }
        assert_eq!(pool.snapshot().current_bytes, 0, "{}", case.name);
    }

    // SQL Server/Fabric decimal conversion rounds before checking precision:
    // 999.995 becomes 1000.00 and therefore fails DECIMAL(5,2). TRY_CONVERT
    // returns NULL for that row (covered above); strict CONVERT must reject it.
    let strict_overflow = "SELECT CONVERT(DECIMAL(5,2), '999.995') AS parsed";
    let plan = bound_plan(strict_overflow, &manager);
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool).unwrap();
    let local_error = local
        .operator
        .next_batch()
        .expect_err("strict decimal conversion must fail after rounding overflow")
        .to_string();
    drop(local);
    assert!(
        local_error.to_ascii_lowercase().contains("decimal"),
        "strict decimal conversion returned an unexpected error: {local_error}"
    );
    let distributed_error = execute_distributed(strict_overflow, &plan, &manager, 3, &pool)
        .expect_err("distributed strict decimal conversion must fail after rounding overflow")
        .to_string();
    assert!(
        distributed_error.to_ascii_lowercase().contains("decimal"),
        "distributed strict decimal conversion returned an unexpected error: {distributed_error}"
    );
    assert_eq!(pool.snapshot().current_bytes, 0, "strict decimal overflow");

    let rejection = "SELECT value FROM STRING_SPLIT('a,b', ',,') AS parts(value)";
    let error = kaveon_sql::logical_plan::sql_to_logical_plan_for_binder(rejection)
        .expect_err("multi-character STRING_SPLIT separator must be rejected")
        .to_string();
    assert!(
        error.contains("STRING_SPLIT separator must be one non-NUL character"),
        "unexpected rejection: {error}"
    );
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn independent_catalog_roots_join_exactly_locally_and_across_workers() {
    let root = std::env::temp_dir().join(format!(
        "kaveon-multi-catalog-federation-{}",
        uuid::Uuid::new_v4()
    ));
    let events_root = root.join("analytics");
    let identity_root = root.join("identity");
    std::fs::create_dir_all(&events_root).unwrap();
    std::fs::create_dir_all(&identity_root).unwrap();

    let mut events_catalog = MemoryCatalog::new(
        "analytics",
        StorageType::Local {
            base_path: events_root.clone(),
        },
    )
    .with_schema("events");
    let events_table = write(&events_root, "events.parquet", &batch(&events(), true));
    events_catalog
        .register_table("events", events_table)
        .unwrap();

    let mut identity_catalog = MemoryCatalog::new(
        "identity",
        StorageType::Local {
            base_path: identity_root.clone(),
        },
    )
    .with_schema("events");
    let users_table = write(&identity_root, "users.parquet", &batch(&users(), false));
    identity_catalog
        .register_table("events", users_table)
        .unwrap();

    let mut manager = CatalogManager::new("analytics", "events");
    manager.register_catalog(Box::new(events_catalog));
    manager.register_catalog(Box::new(identity_catalog));

    let statement = "SELECT e.user_id, u.locale FROM analytics.events.events e JOIN identity.events.users u ON e.user_id = u.user_id WHERE e.user_id < 32 ORDER BY e.user_id, u.locale";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("multi-catalog-federation", 128 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let local_batches = drain(local.operator.as_mut());
    let expected = canonical_rows(&local_batches, true);
    drop(local);
    assert_eq!(
        local_batches[0]
            .schema()
            .fields()
            .iter()
            .map(|field| field.name().clone())
            .collect::<Vec<_>>(),
        vec!["user_id".to_owned(), "locale".to_owned()],
        "qualified SQL column references expose their unqualified result names"
    );
    assert_eq!(pool.snapshot().current_bytes, 0);

    let distributed = execute_distributed(statement, &plan, &manager, 3, &pool)
        .unwrap_or_else(|error| panic!("{statement} distributed: {error}"));
    assert_eq!(
        distributed.first().map(|batch| batch.schema()),
        local_batches.first().map(|batch| batch.schema()),
        "local and distributed result schemas must match across catalog roots"
    );
    let actual = canonical_rows(&distributed, true);
    assert_eq!(actual, expected);
    assert!(!actual.is_empty());
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn distributed_tsql_bit_fields_preserve_signed_width_and_nulls() {
    let directory = std::env::temp_dir().join(format!("kaveon-tsql-bits-{}", uuid::Uuid::new_v4()));
    let manager = events_catalog(&directory);
    let statement = "SELECT user_id, GET_BIT(SET_BIT(actions, 3), 3) AS raised, GET_BIT(SET_BIT(actions, 3, 0), 3) AS cleared, LEFT_SHIFT(actions, -1) AS reverse_shift, RIGHT_SHIFT(actions, 1) AS logical_shift, BIT_COUNT(actions) AS population, GET_BIT(CAST(NULL AS BIGINT), 0) AS absent FROM events ORDER BY user_id, actions LIMIT 5";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("tsql-bits-differential", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert!(!expected.is_empty());
    assert_eq!(actual, expected);
    assert!(
        actual
            .iter()
            .all(|row| row.contains("true") && row.contains("false"))
    );
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_isdate_matches_local_and_rejects_numeric_coercion() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-tsql-isdate-{}", uuid::Uuid::new_v4()));
    let manager = events_catalog(&directory);
    let statement = "SELECT user_id, ISDATE(event_date) AS valid_date, ISDATE(actions) AS numeric_date FROM events ORDER BY user_id LIMIT 5";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("tsql-isdate-differential", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert!(
        actual
            .iter()
            .all(|row| row.contains("true") && row.contains("false"))
    );
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_datepart_weekday_uses_default_datefirst_numbering() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-tsql-datepart-weekday-{}",
        uuid::Uuid::new_v4()
    ));
    let manager = events_catalog(&directory);
    let statement = "SELECT user_id, DATEPART(dw, event_date) AS dw_number, DATEPART(weekday, event_date) AS weekday_number, DATEPART(w, event_date) AS w_number FROM events ORDER BY user_id, event_date LIMIT 20";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("tsql-datepart-weekday-differential", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    assert_eq!(expected.len(), 20);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_default_read_session_prefixes_match_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-tsql-default-session-prefixes-{}",
        uuid::Uuid::new_v4()
    ));
    let manager = events_catalog(&directory);
    let statement = "SET ANSI_NULLS ON; SET QUOTED_IDENTIFIER ON; SET ANSI_WARNINGS ON; SET NOCOUNT ON; SET DATEFIRST 7; SELECT user_id, DATEPART(dw, event_date) AS weekday_number FROM events ORDER BY user_id, event_date LIMIT 20";
    let plan = bound_plan(statement, &manager);
    let pool =
        QueryMemoryPool::new("tsql-default-session-prefixes-differential", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_format_temporal_matches_local() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-tsql-format-{}", uuid::Uuid::new_v4()));
    let manager = events_catalog(&directory);
    let statement = "SELECT FORMAT(TIMESTAMP '2026-02-17 12:34:56.789', 'yyyy-MM-dd HH:mm:ss') AS formatted, FORMAT(DATE '2026-02-17', 'yyyyMMdd') AS compact_date FROM events LIMIT 1";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("tsql-format-differential", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_format_numeric_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-tsql-format-numeric-{}",
        uuid::Uuid::new_v4()
    ));
    let manager = events_catalog(&directory);
    let statement = "SELECT user_id, FORMAT(CAST(actions AS DOUBLE), 'N2') AS grouped, FORMAT(CAST(actions AS DOUBLE), 'F1') AS fixed FROM events ORDER BY user_id, actions LIMIT 12";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("tsql-format-numeric-differential", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_character_code_helpers_match_local() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-tsql-char-codes-{}", uuid::Uuid::new_v4()));
    let manager = events_catalog(&directory);
    let statement = "SELECT user_id, ASCII(country), UNICODE(country), CHAR(actions) FROM events ORDER BY user_id, country, actions LIMIT 12";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("tsql-char-codes-differential", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_nchar_matches_local() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-tsql-nchar-{}", uuid::Uuid::new_v4()));
    let manager = events_catalog(&directory);
    let statement =
        "SELECT user_id, NCHAR(actions) FROM events ORDER BY user_id, country, actions LIMIT 12";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("tsql-nchar-differential", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_string_split_matches_local() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-tsql-string-split-{}", uuid::Uuid::new_v4()));
    let manager = events_catalog(&directory);
    let pool = QueryMemoryPool::new("tsql-string-split-differential", 64 << 20).unwrap();
    for statement in [
        "SELECT value FROM STRING_SPLIT('alpha,beta,gamma', ',') AS parts(value) ORDER BY value",
        "SELECT value, ordinal FROM STRING_SPLIT('alpha,beta,gamma', ',', 1) AS parts(value, ordinal) ORDER BY ordinal",
        "SELECT value FROM events CROSS JOIN LATERAL STRING_SPLIT(CONCAT(country, ',', region), ',') AS parts(value) ORDER BY value LIMIT 20",
        "SELECT user_id, value FROM events CROSS APPLY STRING_SPLIT('alpha,beta;gamma', CASE WHEN user_id % 2 = 0 THEN ',' ELSE ';' END) AS parts(value) ORDER BY user_id, value LIMIT 20",
        "SELECT value FROM events CROSS APPLY STRING_SPLIT(CONCAT(country, ',', region), ',') AS parts(value) ORDER BY value LIMIT 20",
        "SELECT value FROM events OUTER APPLY STRING_SPLIT(CONCAT(country, ',', region), ',') AS parts(value) ORDER BY value LIMIT 20",
    ] {
        let plan = bound_plan(statement, &manager);
        let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
            .unwrap_or_else(|error| panic!("{statement} local: {error}"));
        let expected = canonical_rows(&drain(local.operator.as_mut()), false);
        drop(local);
        let actual = canonical_rows(
            &execute_distributed(statement, &plan, &manager, 3, &pool)
                .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
            false,
        );
        assert_eq!(actual, expected, "{statement}");
    }
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_nullif_matches_local() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-tsql-nullif-{}", uuid::Uuid::new_v4()));
    let manager = events_catalog(&directory);
    let statement =
        "SELECT user_id, NULLIF(actions, 0) FROM events ORDER BY user_id, actions LIMIT 20";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("tsql-nullif-differential", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_round_operation_matches_local() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-tsql-round-{}", uuid::Uuid::new_v4()));
    let manager = events_catalog(&directory);
    let statement = "SELECT user_id, ROUND(CAST(actions AS DOUBLE), 1, 1) FROM events ORDER BY user_id, actions LIMIT 20";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("tsql-round-differential", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_try_parse_matches_local() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-tsql-try-parse-{}", uuid::Uuid::new_v4()));
    let manager = events_catalog(&directory);
    let statement = "SELECT user_id, TRY_PARSE(CAST(actions AS VARCHAR) AS BIGINT) FROM events ORDER BY user_id, actions LIMIT 20";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("tsql-try-parse-differential", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_parse_matches_local() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-tsql-parse-{}", uuid::Uuid::new_v4()));
    let manager = events_catalog(&directory);
    let statement = "SELECT user_id, PARSE(CAST(actions AS VARCHAR) AS BIGINT) FROM events ORDER BY user_id, actions LIMIT 20";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("tsql-parse-differential", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_parse_invariant_temporal_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-tsql-parse-temporal-{}",
        uuid::Uuid::new_v4()
    ));
    let manager = events_catalog(&directory);
    let statement = "SELECT user_id, PARSE(CAST(event_date AS VARCHAR) AS DATE), PARSE(CAST(event_date AS VARCHAR) AS DATETIME2) FROM events ORDER BY user_id, event_date, actions, country LIMIT 20";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("tsql-parse-temporal-differential", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_try_parse_invariant_date_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-tsql-try-parse-date-{}",
        uuid::Uuid::new_v4()
    ));
    let manager = events_catalog(&directory);
    let statement = "SELECT user_id, TRY_PARSE(CASE WHEN user_id % 2 = 0 THEN '2024-12-30' ELSE 'bad' END AS DATE) FROM events ORDER BY user_id LIMIT 20";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("tsql-try-parse-date-differential", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_try_parse_invariant_datetime2_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-tsql-try-parse-datetime2-{}",
        uuid::Uuid::new_v4()
    ));
    let manager = events_catalog(&directory);
    let statement = "SELECT user_id, TRY_PARSE(CASE WHEN user_id % 2 = 0 THEN '2024-12-30T12:34:56.123' ELSE 'bad' END AS DATETIME2) FROM events ORDER BY user_id LIMIT 20";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("tsql-try-parse-datetime2-differential", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_try_parse_invariant_time_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-tsql-try-parse-time-{}",
        uuid::Uuid::new_v4()
    ));
    let manager = events_catalog(&directory);
    let statement = "SELECT user_id, TRY_PARSE(CASE WHEN user_id % 2 = 0 THEN '12:34:56.123' ELSE 'bad' END AS TIME) FROM events ORDER BY user_id LIMIT 20";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("tsql-try-parse-time-differential", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_try_parse_invariant_datetime_targets_match_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-tsql-try-parse-datetime-targets-{}",
        uuid::Uuid::new_v4()
    ));
    let manager = events_catalog(&directory);
    let statement = "SELECT user_id, TRY_PARSE(CASE WHEN user_id % 2 = 0 THEN '2024-12-30T12:34:56.123' ELSE 'bad' END AS DATETIME), TRY_PARSE(CASE WHEN user_id % 2 = 0 THEN '2024-12-30T12:34:56.123' ELSE 'bad' END AS SMALLDATETIME) FROM events ORDER BY user_id LIMIT 20";
    let plan = bound_plan(statement, &manager);
    let pool =
        QueryMemoryPool::new("tsql-try-parse-datetime-targets-differential", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_try_parse_invariant_datetimeoffset_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-tsql-try-parse-datetimeoffset-{}",
        uuid::Uuid::new_v4()
    ));
    let manager = events_catalog(&directory);
    let statement = "SELECT user_id, TRY_PARSE(CASE WHEN user_id % 2 = 0 THEN '2024-12-30T12:34:56+05:30' ELSE 'bad' END AS DATETIMEOFFSET) FROM events ORDER BY user_id LIMIT 20";
    let plan = bound_plan(statement, &manager);
    let pool =
        QueryMemoryPool::new("tsql-try-parse-datetimeoffset-differential", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_try_cast_temporal_targets_match_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-tsql-try-cast-temporal-{}",
        uuid::Uuid::new_v4()
    ));
    let manager = events_catalog(&directory);
    let statement = "SELECT user_id, TRY_CAST(CASE WHEN user_id % 2 = 0 THEN '2024-12-30' ELSE 'bad' END AS DATE), TRY_CAST(CASE WHEN user_id % 2 = 0 THEN '2024-12-30T12:34:56' ELSE 'bad' END AS DATETIME), TRY_CAST(CASE WHEN user_id % 2 = 0 THEN '2024-12-30T12:34:56' ELSE 'bad' END AS DATETIME2), TRY_CAST(CASE WHEN user_id % 2 = 0 THEN '2024-12-30T12:34:56' ELSE 'bad' END AS SMALLDATETIME), TRY_CAST(CASE WHEN user_id % 2 = 0 THEN '2024-12-30T12:34:56+05:30' ELSE 'bad' END AS DATETIMEOFFSET), TRY_CONVERT(DATETIMEOFFSET, CASE WHEN user_id % 2 = 0 THEN '2024-12-30T12:34:56+05:30' ELSE 'bad' END), CONVERT(DATETIMEOFFSET, '2024-12-30T12:34:56+05:30') FROM events ORDER BY user_id LIMIT 20";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("tsql-try-cast-temporal-differential", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_square_matches_local() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-tsql-square-{}", uuid::Uuid::new_v4()));
    let manager = events_catalog(&directory);
    let statement =
        "SELECT user_id, SQUARE(actions) FROM events ORDER BY user_id, actions LIMIT 20";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("tsql-square-differential", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_concat_ws_matches_local_with_null_fields() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-tsql-concat-ws-{}", uuid::Uuid::new_v4()));
    let manager = events_catalog(&directory);
    let statement = "SELECT user_id, CONCAT_WS('-', region, industry, platform) AS label FROM events ORDER BY user_id, region, industry, platform LIMIT 12";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("tsql-concat-ws-differential", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_concat_matches_local_with_null_fields() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-tsql-concat-{}", uuid::Uuid::new_v4()));
    let manager = events_catalog(&directory);
    let statement = "SELECT user_id, CONCAT(region, '-', industry, '-', platform) AS label FROM events ORDER BY user_id, region, industry, platform LIMIT 12";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("tsql-concat-differential", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_quotename_delimiters_match_local() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-tsql-quotename-{}", uuid::Uuid::new_v4()));
    let manager = events_catalog(&directory);
    let statement = "SELECT user_id, QUOTENAME(country) AS bracketed, QUOTENAME(country, '\"') AS quoted FROM events ORDER BY user_id, country LIMIT 12";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("tsql-quotename-differential", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_replicate_matches_local() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-tsql-replicate-{}", uuid::Uuid::new_v4()));
    let manager = events_catalog(&directory);
    let statement = "SELECT user_id, REPLICATE(country, actions - 20) AS repeated FROM events ORDER BY user_id, country LIMIT 12";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("tsql-replicate-differential", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_date_bucket_row_local_width_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-tsql-date-bucket-dynamic-{}",
        uuid::Uuid::new_v4()
    ));
    let manager = events_catalog(&directory);
    let statement = "SELECT user_id, actions, event_date, DATE_BUCKET(month, actions - 20, event_date) AS bucket FROM events ORDER BY user_id, event_date, actions LIMIT 12";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("tsql-date-bucket-dynamic-differential", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_date_bucket_row_local_origin_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-tsql-date-bucket-origin-{}",
        uuid::Uuid::new_v4()
    ));
    let manager = events_catalog(&directory);
    let statement = "SELECT user_id, event_date, DATE_BUCKET(month, 2, event_date, event_date) AS bucket, DATE_BUCKET(month, 1, event_date, TIMESTAMP '2020-02-15 12:34:56') AS timestamp_origin_bucket FROM events ORDER BY user_id, event_date LIMIT 12";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("tsql-date-bucket-origin-differential", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_date_bucket_computed_row_local_origin_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-tsql-date-bucket-computed-origin-{}",
        uuid::Uuid::new_v4()
    ));
    let manager = events_catalog(&directory);
    let statement = "SELECT user_id, event_date, DATE_BUCKET(month, 2, event_date, DATE_ADD('day', 1, event_date)) AS bucket FROM events ORDER BY user_id, event_date LIMIT 12";
    let plan = bound_plan(statement, &manager);
    let pool =
        QueryMemoryPool::new("tsql-date-bucket-computed-origin-differential", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_date_bucket_subsecond_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-tsql-date-bucket-subsecond-{}",
        uuid::Uuid::new_v4()
    ));
    let manager = events_catalog(&directory);
    let statement = "SELECT user_id, DATE_BUCKET(millisecond, 250, CAST(event_date AS TIMESTAMP)) AS millis_bucket, DATE_BUCKET(ms, 250, CAST(event_date AS TIMESTAMP)) AS millis_alias_bucket, DATE_BUCKET(microsecond, 250000, CAST(event_date AS TIMESTAMP)) AS micros_bucket, DATE_BUCKET(mcs, 250000, CAST(event_date AS TIMESTAMP)) AS micros_alias_bucket, DATE_BUCKET(us, 250000, CAST(event_date AS TIMESTAMP)) AS micros_us_alias_bucket FROM events ORDER BY user_id, event_date, actions LIMIT 12";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("tsql-date-bucket-subsecond-differential", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_eomonth_offsets_match_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-tsql-eomonth-offset-{}",
        uuid::Uuid::new_v4()
    ));
    let manager = events_catalog(&directory);
    let statement = "SELECT user_id, EOMONTH(event_date) AS month_end, EOMONTH(event_date, 2) AS shifted_month_end, EOMONTH(event_date, actions - 20) AS row_local_month_end FROM events ORDER BY user_id, event_date, actions, country LIMIT 12";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("tsql-eomonth-offset-differential", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_at_time_zone_fixed_offset_matches_local() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-tsql-at-time-zone-{}", uuid::Uuid::new_v4()));
    let manager = events_catalog(&directory);
    let statement = "SELECT user_id, CAST(event_date AS TIMESTAMP) AT TIME ZONE '+05:30' AS event_time FROM events ORDER BY user_id, event_date, actions, country LIMIT 12";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("tsql-at-time-zone-differential", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_datename_tzoffset_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-tsql-datename-tzoffset-{}",
        uuid::Uuid::new_v4()
    ));
    let manager = events_catalog(&directory);
    let statement = "SELECT user_id, DATENAME(tzoffset, CAST(event_date AS TIMESTAMP) AT TIME ZONE '+05:30') AS offset_text FROM events ORDER BY user_id, event_date, actions, country LIMIT 12";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("tsql-datename-tzoffset-differential", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert!(actual.iter().all(|row| row.contains("+05:30")));
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_time_cast_matches_local() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-tsql-time-cast-{}", uuid::Uuid::new_v4()));
    let manager = events_catalog(&directory);
    let statement = "SELECT user_id, CAST('12:34:56.789' AS TIME) AS parsed_time, TRY_CAST(country AS TIME) AS maybe_time, CONVERT(TIME, '12:34:56.789') AS converted_time, TRY_CONVERT(TIME, country) AS maybe_converted FROM events ORDER BY user_id, event_date, actions, country LIMIT 12";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("tsql-time-cast-differential", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert!(
        actual
            .iter()
            .all(|row| { row.matches("12:34:56.789").count() == 2 })
    );
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_time_convert_styles_match_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-tsql-time-convert-styles-{}",
        uuid::Uuid::new_v4()
    ));
    let manager = events_catalog(&directory);
    let statement = "SELECT user_id, TRY_CONVERT(TIME, CASE WHEN user_id % 2 = 0 THEN '12:34:56' ELSE 'bad' END, 108) AS hms, TRY_CONVERT(TIME, CASE WHEN user_id % 2 = 0 THEN '12:34:56:789' ELSE 'bad' END, 114) AS millis, CONVERT(TIME, '12:34:56', 8) AS literal_hms FROM events ORDER BY user_id, event_date, actions, country LIMIT 12";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("tsql-time-convert-styles-differential", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert!(actual.iter().all(|row| row.contains("12:34:56")));
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_time_dateadd_matches_local() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-tsql-time-dateadd-{}", uuid::Uuid::new_v4()));
    let manager = events_catalog(&directory);
    let statement = "SELECT user_id, DATEADD(hour, user_id, CAST('23:30:00' AS TIME)) AS shifted_hours, DATEADD(millisecond, actions, CAST('23:59:59.999000' AS TIME)) AS shifted_millis, DATEADD(microsecond, user_id, CAST('23:59:59.999999' AS TIME)) AS shifted_micros FROM events ORDER BY user_id, event_date, actions, country LIMIT 12";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("tsql-time-dateadd-differential", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(actual.len(), 12);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_sized_text_cast_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-tsql-sized-text-cast-{}",
        uuid::Uuid::new_v4()
    ));
    let manager = events_catalog(&directory);
    let statement = "SELECT user_id, CAST(country AS VARCHAR(4)) AS short_name, CAST(country AS CHAR(8)) AS fixed_name, TRY_CONVERT(NVARCHAR(3), industry) AS short_industry FROM events ORDER BY user_id, event_date, actions, country LIMIT 12";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("tsql-sized-text-cast-differential", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_choose_matches_local() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-tsql-choose-{}", uuid::Uuid::new_v4()));
    let manager = events_catalog(&directory);
    let statement = "SELECT user_id, CHOOSE(2, region, industry, platform) AS chosen FROM events ORDER BY user_id, region, industry, platform LIMIT 12";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("tsql-choose-differential", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_iif_matches_local() {
    let directory = std::env::temp_dir().join(format!("kaveon-tsql-iif-{}", uuid::Uuid::new_v4()));
    let manager = events_catalog(&directory);
    let statement = "SELECT user_id, IIF(actions > 10, region, 'small') AS bucket FROM events ORDER BY user_id, region, actions LIMIT 12";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("tsql-iif-differential", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_convert_date_literals_match_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-tsql-convert-date-literals-{}",
        uuid::Uuid::new_v4()
    ));
    let manager = events_catalog(&directory);
    let statement = "SELECT CONVERT(DATE, '12/31/2024', 101) AS us_date, CONVERT(DATE, 'Dec 31 2024', 0) AS named_date, CONVERT(DATE, '20241231', 112) AS compact_date FROM events LIMIT 1";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("tsql-convert-date-literals-differential", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_trim_characters_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-tsql-trim-characters-{}",
        uuid::Uuid::new_v4()
    ));
    let manager = events_catalog(&directory);
    let statement = "SELECT user_id, TRIM(BOTH 'x' FROM CONCAT('x', region, 'x')) AS trimmed FROM events ORDER BY user_id, region LIMIT 12";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("tsql-trim-characters-differential", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_trim_leading_and_trailing_characters_match_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-tsql-trim-leading-trailing-{}",
        uuid::Uuid::new_v4()
    ));
    let manager = events_catalog(&directory);
    let statement = "SELECT user_id, TRIM(LEADING 'x' FROM CONCAT('xxx', region)) AS leading_trimmed, TRIM(TRAILING 'x' FROM CONCAT(region, 'xxx')) AS trailing_trimmed FROM events ORDER BY user_id, region LIMIT 12";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("tsql-trim-leading-trailing-differential", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_runtime_timestamp_styles_match_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-tsql-timestamp-style-{}",
        uuid::Uuid::new_v4()
    ));
    let manager = events_catalog(&directory);
    let statement = "SELECT user_id, TRY_CONVERT(DATETIME2, value, 20) AS ts_20, TRY_CONVERT(DATETIME2, value, 21) AS ts_21, TRY_CONVERT(DATETIME2, value, 113) AS ts_113, TRY_CONVERT(DATETIME2, value, 120) AS ts_120, TRY_CONVERT(DATETIME2, value, 121) AS ts_121, TRY_CONVERT(DATETIME2, value, 126) AS ts_126, TRY_CONVERT(DATETIME2, style_0, 0) AS ts_0, TRY_CONVERT(DATETIME2, style_1, 1) AS ts_1, TRY_CONVERT(DATETIME2, style_23, 23) AS ts_23, TRY_CONVERT(DATETIME2, style_102, 102) AS ts_102, TRY_CONVERT(DATETIME2, style_103, 103) AS ts_103, TRY_CONVERT(DATETIME2, style_104, 104) AS ts_104, TRY_CONVERT(DATETIME2, style_105, 105) AS ts_105, TRY_CONVERT(DATETIME2, style_106, 106) AS ts_106, TRY_CONVERT(DATETIME2, style_107, 107) AS ts_107, TRY_CONVERT(DATETIME2, style_113, 113) AS ts_113_date, TRY_CONVERT(DATETIME2, style_110, 110) AS ts_110, TRY_CONVERT(DATETIME2, style_111, 111) AS ts_111, TRY_CONVERT(DATETIME2, style_112, 112) AS ts_112 FROM timestamp_events ORDER BY user_id";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("tsql-timestamp-style-differential", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_current_timestamps_are_statement_stable() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-tsql-current-timestamp-{}",
        uuid::Uuid::new_v4()
    ));
    let manager = events_catalog(&directory);
    let statement = "SELECT user_id, GETDATE() AS local_now, SYSDATETIME() AS precise_now FROM events ORDER BY user_id LIMIT 12";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("tsql-current-timestamp-differential", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_datetime2fromparts_precision_six_matches_local() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-tsql-datetime2-p6-{}", uuid::Uuid::new_v4()));
    let manager = events_catalog(&directory);
    let statement = "SELECT DATETIME2FROMPARTS(2024, 2, 29, 12, 34, 56, 789123, 6) AS rebuilt FROM events LIMIT 1";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("tsql-datetime2-p6-differential", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), true);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        true,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_isnumeric_matches_local() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-tsql-isnumeric-{}", uuid::Uuid::new_v4()));
    let manager = events_catalog(&directory);
    let statement = "SELECT user_id, ISNUMERIC(actions) AS numeric_actions, ISNUMERIC(country) AS numeric_country FROM events ORDER BY user_id LIMIT 5";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("tsql-isnumeric-differential", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert!(
        actual
            .iter()
            .all(|row| row.contains("true") && row.contains("false"))
    );
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_left_and_right_match_local_unicode_semantics() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-tsql-left-right-{}", uuid::Uuid::new_v4()));
    let manager = events_catalog(&directory);
    let statement = "SELECT user_id, LEFT(country, 2) AS country_prefix, RIGHT(country, 2) AS country_suffix, REVERSE(country) AS country_reversed, TRIM(CONCAT(' ', country, ' ')) AS country_trimmed, LTRIM(CONCAT(' ', country)) AS country_ltrimmed, RTRIM(CONCAT(country, ' ')) AS country_rtrimmed FROM events ORDER BY user_id, country LIMIT 5";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("tsql-left-right-differential", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn distributed_tsql_greatest_and_least_match_local_numeric_semantics() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-tsql-extreme-{}", uuid::Uuid::new_v4()));
    let manager = events_catalog(&directory);
    let statement = "SELECT user_id, GREATEST(actions, sessions, duration_sec) AS high_value, LEAST(actions, sessions, errors) AS low_value FROM events";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("tsql-extreme-differential", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// The grouped partial returns the same answer with adaptive partial
/// aggregation enabled or disabled. The two-worker fixture gives each task
/// one bounded input partition, so a task may finish its input before the
/// pass-through mode has another batch to consume; the executor-level suite
/// covers that mode directly.
#[test]
fn the_pass_through_partial_matches_the_aggregating_partial() {
    use kaveon_exec::partitioned::AdaptivePartialSettings;
    let directory =
        std::env::temp_dir().join(format!("kaveon-passthrough-{}", uuid::Uuid::new_v4()));
    let manager = events_catalog(&directory);
    // (statement, whether its output is ordered, and the query budget in
    // MiB). The unordered cases have no final sort: the budget is sized for
    // the partial, not for a sort of every group.
    let cases: [(&str, bool, u64); 4] = [
        (
            "SELECT user_id, duration_sec, latency_p75_ms, COUNT(*) AS n, SUM(actions) AS a, MAX(queries_run) AS q, MIN(event_date) AS d FROM events GROUP BY user_id, duration_sec, latency_p75_ms",
            false,
            // This fixture produces nearly one group per row; 4 MiB is below
            // the aggregate plus retained exchange footprint, so it tests
            // memory refusal rather than equivalence between partial modes.
            8,
        ),
        (
            "SELECT user_id, duration_sec, COUNT(DISTINCT country) AS c, COUNT(*) AS n FROM events GROUP BY user_id, duration_sec",
            false,
            16,
        ),
        (
            "SELECT user_id, surface, COUNT(*) AS n, AVG(latency_p75_ms) AS l, MIN(country) AS c FROM events GROUP BY user_id, surface ORDER BY n DESC, user_id, surface LIMIT 50",
            true,
            4,
        ),
        (
            "SELECT region, COUNT(*) AS n, SUM(actions) AS a FROM events GROUP BY region",
            false,
            4,
        ),
    ];
    let run = |statement: &str, ordered: bool, enabled: bool, budget: u64| -> (Vec<String>, u64) {
        let plan = bound_plan(statement, &manager);
        let pool = QueryMemoryPool::new("passthrough", budget << 20).unwrap();
        // One partial per task, so each reads every row of its task.
        kaveon_exec::local_parallel::set_query_parallelism(&pool, 1).unwrap();
        AdaptivePartialSettings {
            enabled,
            min_rows: 4_000,
            threshold: kaveon_exec::partitioned::ADAPTIVE_PARTIAL_THRESHOLD,
        }
        .register(&pool)
        .unwrap();
        let batches = execute_distributed("passthrough", &plan, &manager, 2, &pool)
            .unwrap_or_else(|error| panic!("{statement}: {error}"));
        assert_eq!(pool.snapshot().current_bytes, 0, "{statement} leaked");
        let passed = kaveon_exec::aggregate::aggregate_metrics(&pool)
            .unwrap()
            .snapshot()
            .partial_passthrough_rows;
        (canonical_rows(&batches, ordered), passed)
    };
    for (statement, ordered, budget) in cases {
        let (aggregating, passed_off) = run(statement, ordered, false, budget);
        let (adaptive, passed_on) = run(statement, ordered, true, budget);
        assert_eq!(
            passed_off, 0,
            "{statement}: passed rows through with the rule off"
        );
        assert_eq!(passed_on, 0, "{statement}: {passed_on} rows passed through");
        assert_eq!(adaptive, aggregating, "{statement}");
        assert!(!adaptive.is_empty());
    }
    let _ = std::fs::remove_dir_all(&directory);
}

/// A join whose build side the budget refuses spills and answers what
/// the in-memory join answers: inner and left joins of the events with
/// themselves on `user_id` (a build of every row), a semi and an anti
/// join with a residual (Q21's shape) and a `NOT IN` whose set holds
/// every user, each through the node-local planner and through the
/// fragments with a spill registered and a budget that refuses the
/// build, against the same statements with an ample budget. The join
/// spill counters say the spill happened.
#[test]
fn a_join_under_a_refusing_budget_spills_and_matches_the_in_memory_join() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-join-spill-{}", uuid::Uuid::new_v4()));
    let manager = events_catalog(&directory);
    let spill_root = directory.join("spill");
    let cases: [(&str, bool); 6] = [
        (
            "SELECT t.country, COUNT(*) AS n, SUM(o.actions) AS a FROM events t JOIN events o ON o.user_id = t.user_id WHERE t.event_date = '2026-07-04' GROUP BY t.country ORDER BY t.country",
            true,
        ),
        (
            "SELECT t.country, COUNT(*) AS n, COUNT(o.user_id) AS m FROM events t LEFT JOIN events o ON o.user_id = t.actions WHERE t.event_date = '2026-07-04' GROUP BY t.country ORDER BY t.country",
            true,
        ),
        (
            "SELECT t.country, COUNT(*) AS n FROM events t WHERE t.event_date = '2026-07-04' AND EXISTS (SELECT * FROM events o WHERE o.user_id = t.user_id AND o.country <> t.country) GROUP BY t.country ORDER BY t.country",
            true,
        ),
        (
            "SELECT t.country, COUNT(*) AS n FROM events t WHERE t.event_date = '2026-07-04' AND NOT EXISTS (SELECT * FROM events o WHERE o.user_id = t.user_id AND o.country <> t.country AND o.actions > t.actions) GROUP BY t.country ORDER BY t.country",
            true,
        ),
        (
            "SELECT COUNT(*) AS n FROM events t WHERE t.event_date = '2026-07-04' AND t.user_id NOT IN (SELECT user_id FROM events WHERE actions > 5)",
            false,
        ),
        (
            "SELECT t.country, COUNT(*) AS n FROM events t WHERE t.event_date = '2026-07-04' AND t.user_id IN (SELECT user_id FROM events WHERE platform <> 'Web') GROUP BY t.country ORDER BY t.country",
            true,
        ),
    ];
    // (local budget, distributed budget): the fragments' final stage
    // holds more beside the join, so its budget is a little larger; a
    // build of every event row needs more than half of either.
    let run = |statement: &str,
               ordered: bool,
               budgets: (u64, u64),
               spill: bool|
     -> (Vec<String>, Vec<String>, u64) {
        let plan = bound_plan(statement, &manager);
        let pools = |budget: u64| -> QueryMemoryPool {
            let pool = QueryMemoryPool::new("join-spill", budget).unwrap();
            if spill {
                kaveon_exec::partitioned::register_spill(
                    &pool,
                    kaveon_exec::spill::SpillManager::new(&spill_root, 256 << 20).unwrap(),
                    8,
                )
                .unwrap();
            }
            pool
        };
        let pool = pools(budgets.0);
        let mut planned = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
            .unwrap_or_else(|error| panic!("{statement}: {error}"));
        let local = canonical_rows(&drain(planned.operator.as_mut()), ordered);
        drop(planned);
        assert_eq!(pool.snapshot().current_bytes, 0, "{statement} leaked");
        let local_spill = kaveon_exec::partitioned::join_spill_metrics(&pool)
            .unwrap()
            .snapshot();
        let pool = pools(budgets.1);
        let batches = execute_distributed("join-spill", &plan, &manager, 2, &pool)
            .unwrap_or_else(|error| panic!("{statement} (distributed): {error}"));
        assert_eq!(
            pool.snapshot().current_bytes,
            0,
            "{statement} (distributed) leaked"
        );
        let distributed_spill = kaveon_exec::partitioned::join_spill_metrics(&pool)
            .unwrap()
            .snapshot();
        (
            local,
            canonical_rows(&batches, ordered),
            local_spill.partitions + distributed_spill.partitions,
        )
    };
    for (statement, ordered) in cases {
        let (local, distributed, partitions) =
            run(statement, ordered, (256 << 20, 256 << 20), false);
        assert_eq!(partitions, 0);
        assert_eq!(local, distributed, "{statement}: local versus distributed");
        assert!(!local.is_empty(), "{statement}");
        let (spilled_local, spilled_distributed, partitions) =
            run(statement, ordered, (3 << 20, 4 << 20), true);
        assert!(partitions > 0, "{statement}: the build was not spilled");
        assert_eq!(spilled_local, local, "{statement}: spilled local");
        assert_eq!(
            spilled_distributed, local,
            "{statement}: spilled distributed"
        );
    }
    let _ = std::fs::remove_dir_all(&directory);
}

/// A distributed join must fail closed when its spill device quota is
/// exhausted.  The refusal must not leave a partially written run or a query
/// reservation behind, because retrying the statement must be safe.
#[test]
fn a_distributed_join_refuses_spill_device_exhaustion_without_leaking_files() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-join-spill-quota-{}", uuid::Uuid::new_v4()));
    let manager = events_catalog(&directory);
    let spill_root = directory.join("spill");
    let spill = kaveon_exec::spill::SpillManager::new(&spill_root, 16).unwrap();
    let plan = bound_plan(
        "SELECT t.country, COUNT(*) AS n FROM events t JOIN events o ON o.user_id = t.user_id WHERE t.event_date = '2026-07-04' GROUP BY t.country ORDER BY t.country",
        &manager,
    );
    let pool = QueryMemoryPool::new("join-spill-quota", 64 << 10).unwrap();
    kaveon_exec::partitioned::register_spill(&pool, spill.clone(), 8).unwrap();

    let error = execute_distributed("join-spill-quota", &plan, &manager, 2, &pool).unwrap_err();
    assert!(
        error.to_string().contains("spill limit exceeded"),
        "unexpected disk-quota error: {error}"
    );
    assert_eq!(pool.snapshot().current_bytes, 0, "join leaked memory");
    assert_eq!(spill.snapshot().current_bytes, 0, "join leaked spill bytes");
    assert_eq!(
        spill.snapshot().runs_written,
        0,
        "partial run was committed"
    );
    assert!(
        std::fs::read_dir(&spill_root)
            .unwrap()
            .flatten()
            .all(|entry| entry
                .file_name()
                .to_string_lossy()
                .starts_with("kaveon-spill-")),
        "unexpected spill artifact remained"
    );
    let _ = std::fs::remove_dir_all(directory);
}

/// A high-cardinality grouped aggregate must preserve the same rows when its
/// distributed final merge is forced to spill. The local result is the
/// reference; both normal and constrained distributed runs must match it and
/// release their query reservations and spill runs.
#[test]
fn a_distributed_grouped_aggregate_under_spill_matches_the_local_result() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-aggregate-spill-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement = "SELECT user_id, duration_sec, COUNT(*) AS n, SUM(actions) AS total FROM events GROUP BY user_id, duration_sec";
    let plan = bound_plan(statement, &manager);

    let reference_pool = QueryMemoryPool::new("aggregate-spill-reference", 256 << 20).unwrap();
    let mut reference = crate::planner::plan_query_with_memory(&plan, &manager, &reference_pool)
        .unwrap_or_else(|error| panic!("{statement}: {error}"));
    let expected = canonical_rows(&drain(reference.operator.as_mut()), false);
    drop(reference);
    assert_eq!(reference_pool.snapshot().current_bytes, 0);

    let run_distributed = |name: &str, budget: u64| {
        let pool = QueryMemoryPool::new(name, budget).unwrap();
        let spill_root = directory.join(name);
        let spill = kaveon_exec::spill::SpillManager::new(&spill_root, 256 << 20).unwrap();
        let spill_metrics = spill.clone();
        kaveon_exec::partitioned::register_spill(&pool, spill, 8).unwrap();
        let plan = bound_plan(statement, &manager);
        let batches = execute_distributed(name, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} ({name}): {error}"));
        let actual = canonical_rows(&batches, false);
        assert_eq!(
            pool.snapshot().current_bytes,
            0,
            "{name} leaked reservations"
        );
        (actual, spill_metrics.snapshot())
    };

    let (normal, normal_spill) = run_distributed("aggregate-normal", 256 << 20);
    assert_eq!(normal, expected, "normal distributed aggregate diverged");
    assert_eq!(normal_spill.bytes_written, 0);

    let (spilled, spill) = run_distributed("aggregate-constrained", 4 << 20);
    assert_eq!(spilled, expected, "spilled distributed aggregate diverged");
    assert!(
        spill.bytes_written > 0,
        "aggregate did not write a spill run"
    );
    assert_eq!(
        spill.current_bytes, 0,
        "aggregate spill runs were not cleaned"
    );
    let _ = std::fs::remove_dir_all(&directory);
}

/// UTF-8 grouping keeps its logical values when the same aggregate is
/// evaluated locally and after the three-worker fragment exchange.  The
/// worker-side path codes each string batch once; this guards that optimization
/// against changing null handling, duplicate groups, or final ordering.
#[test]
fn distributed_utf8_grouped_aggregate_matches_local() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-utf8-group-{}", uuid::Uuid::new_v4()));
    let manager = events_catalog(&directory);
    let statement = "SELECT country, COUNT(*) AS n, SUM(actions) AS total FROM events GROUP BY country ORDER BY country";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("utf8-group-local", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);

    let distributed_pool = QueryMemoryPool::new("utf8-group-distributed", 64 << 20).unwrap();
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &distributed_pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(distributed_pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// Outer and cross joins use the same executable fragment path as inner joins.
/// Keep their qualification separate from the spill gate because a filtered
/// right/full build may legitimately fit in memory and therefore need not
/// increment the spill counter.
#[test]
fn distributed_outer_and_cross_joins_match_the_local_result() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-join-modes-{}", uuid::Uuid::new_v4()));
    let manager = events_catalog(&directory);
    let cases: [(&str, bool); 4] = [
        (
            "SELECT t.country, COUNT(*) AS n FROM events t RIGHT JOIN events o ON o.user_id = t.user_id WHERE o.event_date = '2026-07-04' GROUP BY t.country ORDER BY t.country",
            true,
        ),
        (
            "SELECT t.country, COUNT(*) AS n FROM events t FULL JOIN events o ON o.user_id = t.user_id WHERE t.event_date = '2026-07-04' OR o.event_date = '2026-07-04' GROUP BY t.country ORDER BY t.country",
            true,
        ),
        (
            "SELECT COUNT(*) AS n FROM events t CROSS JOIN events o WHERE t.user_id = o.user_id",
            false,
        ),
        (
            "SELECT COUNT(*) AS n FROM events t JOIN events o ON t.user_id = o.user_id AND t.actions >= o.actions",
            false,
        ),
    ];
    for (statement, ordered) in cases {
        let plan = bound_plan(statement, &manager);
        let pool = QueryMemoryPool::new("join-modes", 256 << 20).unwrap();
        let mut local_plan = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
            .unwrap_or_else(|error| panic!("{statement}: {error}"));
        let local = canonical_rows(&drain(local_plan.operator.as_mut()), ordered);
        drop(local_plan);
        assert_eq!(
            pool.snapshot().current_bytes,
            0,
            "{statement} leaked locally"
        );
        let pool = QueryMemoryPool::new("join-modes", 256 << 20).unwrap();
        let distributed = execute_distributed("join-modes", &plan, &manager, 2, &pool)
            .unwrap_or_else(|error| panic!("{statement} (distributed): {error}"));
        assert_eq!(
            pool.snapshot().current_bytes,
            0,
            "{statement} leaked distributed"
        );
        assert_eq!(canonical_rows(&distributed, ordered), local, "{statement}");
        assert!(!local.is_empty(), "{statement}");
    }
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn scalar_multiple_rows_fails_identically_in_local_and_distributed_plans() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-scalar-cardinality-{}",
        uuid::Uuid::new_v4()
    ));
    let manager = events_catalog(&directory);
    let statement = "SELECT (SELECT x FROM (VALUES (1), (2)) AS inner_values(x)) AS scalar_value";
    let plan = bound_plan(statement, &manager);

    let pool = QueryMemoryPool::new("scalar-cardinality-local", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local planning: {error}"));
    let local_error = local
        .operator
        .next_batch()
        .expect_err("two scalar rows must fail locally");
    assert!(
        matches!(
            &local_error,
            kaveon_core::KaveonError::ScalarSubqueryMultipleRows
        ),
        "unexpected local error identity: {local_error}"
    );

    let pool = QueryMemoryPool::new("scalar-cardinality-distributed", 64 << 20).unwrap();
    let distributed_error = execute_distributed(statement, &plan, &manager, 2, &pool)
        .expect_err("two scalar rows must fail in distributed fragments");
    assert!(
        matches!(
            &distributed_error,
            kaveon_core::KaveonError::ScalarSubqueryMultipleRows
        ),
        "unexpected distributed error identity: {distributed_error}"
    );
    assert_eq!(local_error.to_string(), distributed_error.to_string());
    assert_eq!(
        local_error.to_string(),
        "Scalar sub-query has returned multiple rows"
    );
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// The statements the cube answers over the events directory, each with
/// the scanned statement it must equal: the same text, or — for a
/// distinct count the `approximate` setting lowers — the `APPROX_*`
/// spelling on the row path and the exact spelling within the error.
const CUBE_CASES: &[(&str, &str)] = &[
    (
        "cube_grand_total",
        "SELECT COUNT(*), SUM(actions), COUNT(actions), MIN(latency_p75_ms), MAX(latency_p75_ms), SUM(errors) FROM {T}",
    ),
    (
        "cube_subset_of_measures",
        "SELECT MAX(latency_p75_ms) AS slowest FROM {T}",
    ),
    (
        "cube_one_dimension",
        "SELECT region, SUM(actions), COUNT(*) FROM {T} GROUP BY region",
    ),
    (
        "cube_null_dimension",
        "SELECT industry, COUNT(*) AS n, MIN(latency_p75_ms) FROM {T} GROUP BY industry",
    ),
    (
        "cube_two_dimensions",
        "SELECT platform, region, SUM(errors), MAX(latency_p75_ms) FROM {T} GROUP BY region, platform",
    ),
    (
        "cube_time_grain",
        "SELECT event_date, COUNT(*), SUM(actions) FROM {T} GROUP BY event_date",
    ),
    (
        "cube_time_and_dimension",
        "SELECT event_date, platform, SUM(actions) FROM {T} GROUP BY event_date, platform",
    ),
    (
        "cube_predicate_grand_total",
        "SELECT COUNT(*), SUM(actions) FROM {T} WHERE region = 'Europe'",
    ),
    (
        "cube_predicate_in_rolled_up",
        "SELECT platform, SUM(actions), COUNT(actions) FROM {T} WHERE region IN ('Europe', 'North America') GROUP BY platform",
    ),
    (
        "cube_predicate_and_group_same_axis",
        "SELECT region, MIN(latency_p75_ms) FROM {T} WHERE region = 'Asia' GROUP BY region",
    ),
    (
        "cube_predicate_no_match",
        "SELECT COUNT(*), SUM(actions), MAX(latency_p75_ms) FROM {T} WHERE platform = 'Console'",
    ),
    (
        "cube_two_predicates",
        "SELECT SUM(errors) FROM {T} WHERE region = 'Europe' AND platform = 'Web'",
    ),
    (
        "cube_approx_distinct",
        "SELECT region, APPROX_COUNT_DISTINCT(user_id) AS users FROM {T} GROUP BY region",
    ),
    (
        "cube_approx_distinct_filtered",
        "SELECT APPROX_COUNT_DISTINCT(user_id) FROM {T} WHERE platform IN ('Web', 'Mobile')",
    ),
];

#[test]
fn the_cube_answers_what_the_row_path_answers() {
    let directory =
        std::env::temp_dir().join(format!("kaveon-differential-cube-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let events = events();
    let mut catalog = MemoryCatalog::new(
        "lake",
        StorageType::Local {
            base_path: PathBuf::from(&directory),
        },
    )
    .with_schema("events");
    let parts = write_directory(&directory, "events_parts", &batch(&events, false), 3);
    let schema = parts.arrow_schema.clone();
    catalog.register_table("events", parts).unwrap();
    let mut manager = CatalogManager::new("lake", "events");
    manager.register_catalog(Box::new(catalog));
    let shape = kaveon_core::TableShape::parse(
        &[
            "region:10".into(),
            "platform:5".into(),
            "industry:10".into(),
        ],
        &[
            "actions:sum,count".into(),
            "latency_p75_ms:min,max".into(),
            "errors:sum".into(),
            "user_id:count_distinct".into(),
        ],
        Some("event_date:day:40"),
    )
    .unwrap();
    let built = kaveon_storage::build_cube(
        directory.join("events_parts").to_str().unwrap(),
        DataFormat::Parquet,
        kaveon_core::TableId::new("table:lake:events:events_parts").unwrap(),
        &shape,
        &kaveon_storage::CubeBuildOptions {
            memory: None,
            threads: 3,
            max_cells: 100_000,
        },
    )
    .unwrap();
    assert!(built.cube.excluded.is_empty(), "{:?}", built.cube.excluded);
    let optimized_as = |statement: &str, approximate: bool| -> LogicalPlan {
        let mut plan = if approximate {
            kaveon_sql::logical_plan::sql_to_logical_plan_for_binder_approximate(statement)
        } else {
            kaveon_sql::logical_plan::sql_to_logical_plan_for_binder(statement)
        }
        .unwrap();
        crate::planner::qualify_tables(&mut plan, "lake", "events");
        let plan = kaveon_optim::binder::bind(plan, &manager)
            .unwrap_or_else(|error| panic!("{statement}: {error}"));
        let plan = kaveon_optim::rules::push_filter_down(plan);
        kaveon_optim::rules::push_projection_down(plan)
    };
    let scanned = |plan: &LogicalPlan, statement: &str| -> (Vec<String>, Vec<String>) {
        let pool = QueryMemoryPool::new("differential-cube", 256 * 1024 * 1024).unwrap();
        let mut planned = crate::planner::plan_query_with_memory(plan, &manager, &pool)
            .unwrap_or_else(|error| panic!("{statement}: {error}"));
        let columns = planned
            .operator
            .schema()
            .fields()
            .iter()
            .map(|field| format!("{}:{}", field.name(), field.data_type()))
            .collect();
        let rows = canonical_rows(&drain(planned.operator.as_mut()), false);
        drop(planned);
        (columns, rows)
    };
    let from_cube = |plan: &LogicalPlan, statement: &str| -> (Vec<String>, Vec<String>) {
        let query = kaveon_optim::cube::match_cube_query(plan, &shape, &schema)
            .unwrap_or_else(|| panic!("{statement}: the cube does not cover it"));
        let batch = kaveon_optim::cube::answer(&query, &built.cube, &schema)
            .unwrap()
            .unwrap_or_else(|| panic!("{statement}: the cube holds no grouping for it"));
        let columns = batch
            .schema()
            .fields()
            .iter()
            .map(|field| format!("{}:{}", field.name(), field.data_type()))
            .collect();
        (columns, canonical_rows(&[batch], false))
    };
    let mut mismatches = Vec::new();
    for (name, template) in CUBE_CASES {
        let statement = template.replace("{T}", "events_parts");
        let plan = optimized_as(&statement, false);
        let (scanned_columns, scanned_rows) = scanned(&plan, &statement);
        let (cube_columns, cube_rows) = from_cube(&plan, &statement);
        assert!(!scanned_rows.is_empty(), "{name} returned no rows");
        if scanned_columns != cube_columns {
            mismatches.push(format!(
                "{name}: scanned columns {scanned_columns:?} versus cube {cube_columns:?}"
            ));
        }
        // Additive measures and the row count are exact; the distinct
        // sketches merge exactly, so the estimates are the same numbers.
        if rows_differ(&scanned_rows, &cube_rows, 0.0) {
            mismatches.push(format!(
                "{name}: scanned {:?} versus cube {:?}",
                scanned_rows.iter().take(3).collect::<Vec<_>>(),
                cube_rows.iter().take(3).collect::<Vec<_>>()
            ));
        }
    }
    // A plain COUNT(DISTINCT) under the `approximate` setting: the cube
    // answers under COUNT's name what the sketch computes, and within the
    // sketch's error of the exact count.
    {
        let statement = "SELECT region, COUNT(DISTINCT user_id) AS users, COUNT(*) AS n FROM events_parts GROUP BY region";
        let approximate = optimized_as(statement, true);
        let (cube_columns, cube_rows) = from_cube(&approximate, statement);
        let (computed_columns, computed_rows) = scanned(&approximate, statement);
        assert_eq!(cube_columns, computed_columns);
        assert_eq!(cube_columns[1], "users:Int64");
        assert!(!rows_differ(&computed_rows, &cube_rows, 0.0));
        let (_, exact_rows) = scanned(&optimized_as(statement, false), statement);
        let error = kaveon_core::HllSketch::default_precision().standard_error();
        assert!(rows_differ(&exact_rows, &cube_rows, 0.0));
        assert!(!rows_differ(&exact_rows, &cube_rows, 3.0 * error));
        // The exact spelling is never answered from the cube.
        assert!(
            kaveon_optim::cube::match_cube_query(&optimized_as(statement, false), &shape, &schema)
                .is_none()
        );
    }
    let _ = std::fs::remove_dir_all(&directory);
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

/// `ANALYZE … WITH (sketches = true)` on the workers is the coordinator's
/// read: the one `COLUMN_STATISTICS` statement over the single-file
/// dictionary table, its scan split by row group across two in-process
/// workers, folded into the metadata document, against the storage
/// builder's full read of the same file — rows, bounds, null counts and
/// exactness flags equal, the HyperLogLog registers identical (merges are
/// exact whatever the partitioning), the KLL sketches agreeing on every
/// decile within the sketch's rank error.
#[test]
fn the_distributed_statistics_read_matches_the_coordinator_build() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-differential-statistics-{}",
        uuid::Uuid::new_v4()
    ));
    let manager = events_catalog(&directory);
    let location = directory.join("events.parquet");
    let table_id = kaveon_core::TableId::new("table:lake:events:events").unwrap();
    let local = kaveon_storage::full_statistics(
        location.to_str().unwrap(),
        DataFormat::Parquet,
        table_id.clone(),
        &kaveon_storage::FullScanOptions {
            memory: None,
            threads: 1,
            columns: None,
        },
    )
    .unwrap();
    let mut distributed = kaveon_storage::metadata_statistics(
        location.to_str().unwrap(),
        DataFormat::Parquet,
        table_id,
    )
    .unwrap();
    let selected = kaveon_storage::sketched_columns(&distributed, None).unwrap();
    assert_eq!(selected.len(), distributed.columns.len());
    let statement = crate::api::statistics_read_sql(&distributed, &selected, "events");
    assert!(statement.starts_with("SELECT COUNT(*), COLUMN_STATISTICS(\"user_id\"), "));
    let plan = bound_plan(&statement, &manager);
    let pool = QueryMemoryPool::new("differential-statistics", 256 * 1024 * 1024).unwrap();
    // Two workers over one file: each scan task takes the row groups of
    // its partition, so the rows are read once between them.
    let batches = execute_distributed(&statement, &plan, &manager, 2, &pool).unwrap();
    let rows = crate::api::batches_to_json(&batches);
    assert_eq!(rows.len(), 1);
    crate::api::apply_statistics_read_row(&mut distributed, &selected, &rows[0]).unwrap();

    assert_eq!(distributed.depth, kaveon_core::StatisticsDepth::Full);
    assert_eq!(distributed.rows, local.rows);
    assert_eq!(distributed.rows, ROWS as u64);
    assert_eq!(distributed.source_version, local.source_version);
    assert_eq!(distributed.per_file, local.per_file);
    for (column, expected) in distributed.columns.iter().zip(&local.columns) {
        assert_eq!(column.name, expected.name);
        assert_eq!(column.null_count, expected.null_count, "{}", column.name);
        assert_eq!(column.min, expected.min, "{}", column.name);
        assert_eq!(column.max, expected.max, "{}", column.name);
        assert!(column.bounds_exact, "{}", column.name);
        assert_eq!(column.distinct, expected.distinct, "{}", column.name);
        assert_eq!(column.distinct_exact, None);
        match (&column.quantiles, &expected.quantiles) {
            (Some(theirs), Some(ours)) => {
                assert_eq!(theirs.count(), ours.count(), "{}", column.name);
                // Each sketch's rank of a value is within its error of the
                // true rank, so the two agree within twice it — at every
                // decile of the coordinator's sketch (a value's rank, not
                // the decile itself: the columns hold ties).
                let error = 2.0 * ours.rank_error();
                for decile in 1..10 {
                    let fraction = f64::from(decile) / 10.0;
                    let value = ours.quantile(fraction).unwrap();
                    let (rank, expected) = (theirs.rank(value), ours.rank(value));
                    assert!(
                        (rank - expected).abs() <= error,
                        "{}: {value} ranks {rank} in the workers' sketch, {expected} in the coordinator's",
                        column.name
                    );
                }
            }
            (None, None) => assert!(!kaveon_core::sketch::quantile_sketchable(&column.data_type)),
            (theirs, ours) => panic!("{}: {theirs:?} versus {ours:?}", column.name),
        }
    }
    // What the document says is what a client reads back.
    let bytes = distributed.to_json_bytes().unwrap();
    assert_eq!(
        kaveon_core::TableStatistics::from_json_bytes(&bytes).unwrap(),
        distributed
    );
    let _ = std::fs::remove_dir_all(&directory);
}

/// `ANALYZE … WITH (cube = true)` on the workers is the coordinator's
/// build: every grouping of the declared shape as one `GROUP BY`
/// statement through the three-worker fragments, its rows typed back into
/// cells, against the storage builder's cube over the same directory —
/// cell for cell, the additive measures exact and the distinct sketches
/// bit-identical. An axis over its cap is excluded the same way: the
/// single-axis statement reads one row past the cap and stops.
#[test]
fn the_distributed_cube_read_matches_the_coordinator_build() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-differential-cube-read-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let events = events();
    let mut catalog = MemoryCatalog::new(
        "lake",
        StorageType::Local {
            base_path: PathBuf::from(&directory),
        },
    )
    .with_schema("events");
    let parts = write_directory(&directory, "events_parts", &batch(&events, false), 3);
    catalog.register_table("events", parts).unwrap();
    let mut manager = CatalogManager::new("lake", "events");
    manager.register_catalog(Box::new(catalog));
    let location = directory.join("events_parts");
    let table_id = kaveon_core::TableId::new("table:lake:events:events_parts").unwrap();
    let statistics = kaveon_storage::metadata_statistics(
        location.to_str().unwrap(),
        DataFormat::Parquet,
        table_id.clone(),
    )
    .unwrap();
    let pool = QueryMemoryPool::new("differential-cube-read", 256 * 1024 * 1024).unwrap();
    let dimensions = |country: Option<&str>| {
        let mut dimensions = vec![
            "region:10".to_owned(),
            "platform:5".into(),
            "industry:10".into(),
        ];
        dimensions.extend(country.map(str::to_owned));
        dimensions
    };
    let measures = [
        "actions:sum,count".to_owned(),
        "latency_p75_ms:min,max".into(),
        "errors:sum".into(),
        "user_id:count_distinct".into(),
    ];
    // Within every cap, and with a country axis over its cap of three.
    for country in [None, Some("country:3")] {
        let shape = kaveon_core::TableShape::parse(
            &dimensions(country),
            &measures,
            Some("event_date:day:40"),
        )
        .unwrap();
        let local = kaveon_storage::build_cube(
            location.to_str().unwrap(),
            DataFormat::Parquet,
            table_id.clone(),
            &shape,
            &kaveon_storage::CubeBuildOptions {
                memory: None,
                threads: 3,
                max_cells: 100_000,
            },
        )
        .unwrap()
        .cube;
        let axes = shape.axes();
        let mut excluded = Vec::new();
        let mut read = Vec::new();
        for grouping in shape.groupings() {
            if grouping.iter().any(|axis| excluded.contains(axis)) {
                continue;
            }
            let statement = crate::api::cube_grouping_read(
                &shape,
                &statistics.columns,
                &grouping,
                "events_parts",
            );
            let plan = bound_plan(&statement.sql, &manager);
            let batches = execute_distributed(&statement.sql, &plan, &manager, 3, &pool)
                .unwrap_or_else(|error| panic!("{}: {error}", statement.sql));
            let rows = crate::api::batches_to_json(&batches);
            if let (Some(limit), [axis]) = (statement.limit, grouping.as_slice())
                && rows.len() as u64 >= limit
            {
                excluded.push(*axis);
                assert_eq!(axes[*axis].column, "country");
                continue;
            }
            read.push(
                crate::api::cube_grouping_from_rows(&shape, &statistics.columns, &grouping, &rows)
                    .unwrap(),
            );
        }
        assert_eq!(
            local
                .excluded
                .iter()
                .map(|axis| axis.column.as_str())
                .collect::<Vec<_>>(),
            excluded
                .iter()
                .map(|axis| axes[*axis].column.as_str())
                .collect::<Vec<_>>()
        );
        assert_eq!(read.len(), local.groupings.len());
        // (), the four axes within their caps, their six pairs.
        assert_eq!(read.len(), 11);
        for (grouping, expected) in read.iter().zip(&local.groupings) {
            assert_eq!(grouping.axes, expected.axes);
            assert_eq!(
                grouping.cells.len(),
                expected.cells.len(),
                "grouping {:?}",
                grouping.axes
            );
            for (cell, expected) in grouping.cells.iter().zip(&expected.cells) {
                assert_eq!(cell, expected, "grouping {:?}", grouping.axes);
            }
        }
    }
    let _ = std::fs::remove_dir_all(&directory);
}

/// FETCH ... WITH TIES must preserve the complete boundary peer set when
/// worker candidates are merged. Compare a three-worker result with the
/// single-partition reference and repeat the distributed run to guard the
/// tie ordering against task completion order.
#[test]
fn distributed_global_topn_fetch_with_ties_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-global-topn-fetch-ties-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement =
        "SELECT country, actions FROM events ORDER BY actions DESC FETCH FIRST 1 ROW WITH TIES";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-global-topn-fetch-ties", 256 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    assert!(!expected.is_empty());
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    let repeat = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed repeat: {error}")),
        false,
    );
    assert_eq!(repeat, actual);
    assert!(actual.len() > 1, "fixture must exercise a peer set");
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// FETCH WITH TIES uses an internal rank to find the boundary peers, but
/// that rank is not part of the SQL result. Keep exact output shape and row
/// regressions for both the ordinary and OFFSET forms.
#[test]
fn fetch_with_ties_hides_internal_rank_from_exact_result_shape() {
    let directory = std::env::temp_dir().join(format!(
        "fetch-with-ties-result-shape-{}",
        uuid::Uuid::new_v4()
    ));
    let manager = events_catalog(&directory);
    let pool = QueryMemoryPool::new("fetch-with-ties-result-shape", 64 << 20).unwrap();
    for (statement, expected_rows) in [
        (
            "SELECT id, score FROM (VALUES (1, 10), (2, 9), (3, 9), (4, 8)) AS t(id, score) ORDER BY score DESC FETCH FIRST 2 ROWS WITH TIES",
            vec!["1\u{1f}10", "2\u{1f}9", "3\u{1f}9"],
        ),
        (
            "SELECT id, score FROM (VALUES (1, 10), (2, 9), (3, 9), (4, 8), (5, 8)) AS t(id, score) ORDER BY score DESC OFFSET 1 ROWS FETCH NEXT 2 ROWS WITH TIES",
            vec!["2\u{1f}9", "3\u{1f}9"],
        ),
    ] {
        let plan = bound_plan(statement, &manager);
        let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
            .unwrap_or_else(|error| panic!("{statement}: {error}"));
        let batches = drain(local.operator.as_mut());
        let schema = batches[0].schema();
        assert_eq!(
            schema
                .fields()
                .iter()
                .map(|field| (field.name().as_str(), field.data_type().clone()))
                .collect::<Vec<_>>(),
            vec![("id", DataType::Int64), ("score", DataType::Int64)],
            "{statement} output schema"
        );
        assert_eq!(canonical_rows(&batches, true), expected_rows, "{statement}");
        drop(local);
    }
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// LAST_VALUE returns its selected input value without changing its declared
/// VARCHAR bound. Check the physical result schema and peer-group values;
/// the SQL-side bound is separately asserted in `trino_varchar` tests.
#[test]
fn last_value_default_frame_preserves_exact_result_schema_and_rows() {
    let directory = std::env::temp_dir().join(format!(
        "last-value-default-frame-shape-{}",
        uuid::Uuid::new_v4()
    ));
    let manager = events_catalog(&directory);
    let statement = "SELECT id, peer, value, LAST_VALUE(value) OVER (ORDER BY peer) AS default_last FROM (VALUES (1, 1, 'a'), (2, 1, 'b'), (3, 2, 'c')) AS t(id, peer, value) ORDER BY id";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("last-value-default-frame-shape", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement}: {error}"));
    let batches = drain(local.operator.as_mut());
    assert_eq!(batches.len(), 1, "{statement}");
    let batch = &batches[0];
    assert_eq!(
        batch
            .schema()
            .fields()
            .iter()
            .map(|field| (field.name().as_str(), field.data_type().clone()))
            .collect::<Vec<_>>(),
        vec![
            ("id", DataType::Int64),
            ("peer", DataType::Int64),
            ("value", DataType::Utf8),
            ("default_last", DataType::Utf8),
        ],
        "{statement} output schema"
    );
    assert_eq!(
        canonical_rows(&batches, true),
        vec![
            "1\u{1f}1\u{1f}a\u{1f}b",
            "2\u{1f}1\u{1f}b\u{1f}b",
            "3\u{1f}2\u{1f}c\u{1f}c"
        ],
        "{statement} rows"
    );
    drop(local);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// Decimal scalar ARRAY_REPEAT must preserve Arrow precision/scale through
/// fragment serialization and match node-local evaluation.
#[test]
fn distributed_array_repeat_decimal_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-array-repeat-decimal-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let manager = events_catalog(&directory);
    let statement =
        "SELECT ARRAY_REPEAT(CAST(actions AS DECIMAL(8, 2)), 2) AS values FROM events LIMIT 4";
    let plan = bound_plan(statement, &manager);
    let pool = QueryMemoryPool::new("distributed-array-repeat-decimal", 64 << 20).unwrap();
    let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool)
        .unwrap_or_else(|error| panic!("{statement} local: {error}"));
    let expected = canonical_rows(&drain(local.operator.as_mut()), false);
    drop(local);
    let actual = canonical_rows(
        &execute_distributed(statement, &plan, &manager, 3, &pool)
            .unwrap_or_else(|error| panic!("{statement} distributed: {error}")),
        false,
    );
    assert_eq!(actual, expected);
    assert_eq!(pool.snapshot().current_bytes, 0);
    let _ = std::fs::remove_dir_all(directory);
}

/// Multi-key integer candidates must stay exact when the final TopN merges
/// many worker streams, including workers with no assigned files.
#[test]
fn distributed_global_topn_multi_integer_heap_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-global-topn-multi-integer-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let schema = Arc::new(Schema::new(vec![
        Field::new("score", DataType::Int64, false),
        Field::new("sequence", DataType::UInt64, false),
        Field::new("payload", DataType::Utf8, false),
    ]));
    let rows = 33 * 16;
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from_iter_values((0..rows).map(|id| {
                match id % 5 {
                    0 => i64::MIN,
                    1 => i64::MAX,
                    _ => id % 5 - 3,
                }
            }))),
            Arc::new(UInt64Array::from_iter_values(
                (0..rows).map(|id| u64::MAX - id as u64),
            )),
            Arc::new(StringArray::from(
                (0..rows)
                    .map(|id| format!("payload-{id}"))
                    .collect::<Vec<_>>(),
            )),
        ],
    )
    .unwrap();
    let mut catalog = MemoryCatalog::new(
        "lake",
        StorageType::Local {
            base_path: directory.clone(),
        },
    )
    .with_schema("events");
    let meta = write_directory(&directory, "ranked", &batch, 33);
    catalog.register_table("events", meta).unwrap();
    let mut manager = CatalogManager::new("lake", "events");
    manager.register_catalog(Box::new(catalog));
    for score_direction in ["ASC", "DESC"] {
        for sequence_direction in ["ASC", "DESC"] {
            let statement = format!(
                "SELECT score, sequence, payload FROM ranked ORDER BY score {score_direction}, sequence {sequence_direction} LIMIT 73 OFFSET 19"
            );
            let plan = bound_plan(&statement, &manager);
            let pool = QueryMemoryPool::new("global-topn-multi-integer", 64 << 20).unwrap();
            let mut local = crate::planner::plan_query_with_memory(&plan, &manager, &pool).unwrap();
            let expected = canonical_rows(&drain(local.operator.as_mut()), true);
            drop(local);
            assert_eq!(expected.len(), 73);
            for workers in [3, 17, 40] {
                let actual =
                    execute_distributed(&statement, &plan, &manager, workers, &pool).unwrap();
                assert_eq!(
                    canonical_rows(&actual, true),
                    expected,
                    "{statement}, workers={workers}"
                );
                assert_eq!(pool.snapshot().current_bytes, 0);
            }
        }
    }
    let _ = std::fs::remove_dir_all(directory);
}

/// Decimal128 heap keys retain adjacent precision-38 values across local
/// planning, worker candidates, exchange serialization, and final OFFSET.
#[test]
fn distributed_global_topn_multi_decimal_heap_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-global-topn-multi-decimal-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let schema = Arc::new(Schema::new(vec![
        Field::new("score", DataType::Decimal128(38, 6), true),
        Field::new("sequence", DataType::Decimal128(38, 2), true),
        Field::new("id", DataType::Int64, false),
    ]));
    let rows = 33 * 16;
    let extreme = 10_i128.pow(38) - 1;
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(
                Decimal128Array::from_iter((0..rows).map(|id| match id % 7 {
                    0 => None,
                    1 => Some(-extreme),
                    2 => Some(extreme),
                    _ => Some(i128::from(id % 5 - 3)),
                }))
                .with_precision_and_scale(38, 6)
                .unwrap(),
            ),
            Arc::new(
                Decimal128Array::from_iter(
                    (0..rows).map(|id| (id % 11 != 0).then_some(extreme - i128::from(id))),
                )
                .with_precision_and_scale(38, 2)
                .unwrap(),
            ),
            Arc::new(Int64Array::from_iter_values(0..rows)),
        ],
    )
    .unwrap();
    let mut catalog = MemoryCatalog::new(
        "lake",
        StorageType::Local {
            base_path: directory.clone(),
        },
    )
    .with_schema("events");
    let meta = write_directory(&directory, "decimal_ranked", &batch, 33);
    catalog.register_table("events", meta).unwrap();
    let mut manager = CatalogManager::new("lake", "events");
    manager.register_catalog(Box::new(catalog));
    for score_direction in ["ASC", "DESC"] {
        for sequence_direction in ["ASC", "DESC"] {
            for null_order in ["FIRST", "LAST"] {
                for predicate in ["", "WHERE score IS NOT NULL AND sequence IS NOT NULL"] {
                    let statement = format!(
                        "SELECT score, sequence, id FROM decimal_ranked {predicate} ORDER BY score {score_direction} NULLS {null_order}, sequence {sequence_direction} NULLS {null_order}, id ASC LIMIT 73 OFFSET 19"
                    );
                    let plan = bound_plan(&statement, &manager);
                    let pool = QueryMemoryPool::new("global-topn-multi-decimal", 64 << 20).unwrap();
                    let mut local =
                        crate::planner::plan_query_with_memory(&plan, &manager, &pool).unwrap();
                    let local_batches = drain(local.operator.as_mut());
                    let schema = local_batches[0].schema();
                    let expected = arrow::compute::concat_batches(&schema, &local_batches).unwrap();
                    drop(local);
                    assert_eq!(expected.num_rows(), 73);
                    for workers in [3, 17, 40] {
                        let actual =
                            execute_distributed(&statement, &plan, &manager, workers, &pool)
                                .unwrap();
                        let actual = arrow::compute::concat_batches(&schema, &actual).unwrap();
                        assert_eq!(actual, expected, "{statement}, workers={workers}");
                        assert_eq!(pool.snapshot().current_bytes, 0);
                    }
                }
            }
        }
    }
    let _ = std::fs::remove_dir_all(directory);
}

/// UTF-8 keys retain binary ordering through typed worker-head selection,
/// exchange serialization, nullable fallback, and final OFFSET.
#[test]
fn distributed_global_topn_multi_utf8_heap_matches_local() {
    let directory = std::env::temp_dir().join(format!(
        "kaveon-global-topn-multi-utf8-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let schema = Arc::new(Schema::new(vec![
        Field::new("name", DataType::Utf8, true),
        Field::new("suffix", DataType::Utf8, true),
        Field::new("id", DataType::Int64, false),
    ]));
    let names = ["", "a", "aa", "e\u{301}", "é", "中", "🙂"];
    let rows = 33 * 16;
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(StringArray::from_iter((0..rows).map(|id| {
                (id % 7 != 0).then_some(names[id as usize % names.len()])
            }))),
            Arc::new(StringArray::from_iter((0..rows).map(|id| {
                (id % 11 != 0)
                    .then(|| format!("{}{}", "shared-prefix".repeat(16), names[id as usize % 3]))
            }))),
            Arc::new(Int64Array::from_iter_values(0..rows)),
        ],
    )
    .unwrap();
    let mut catalog = MemoryCatalog::new(
        "lake",
        StorageType::Local {
            base_path: directory.clone(),
        },
    )
    .with_schema("events");
    let meta = write_directory(&directory, "utf8_ranked", &batch, 33);
    catalog.register_table("events", meta).unwrap();
    let mut manager = CatalogManager::new("lake", "events");
    manager.register_catalog(Box::new(catalog));
    for name_direction in ["ASC", "DESC"] {
        for suffix_direction in ["ASC", "DESC"] {
            for null_order in ["FIRST", "LAST"] {
                for predicate in ["", "WHERE name IS NOT NULL AND suffix IS NOT NULL"] {
                    let statement = format!(
                        "SELECT name, suffix, id FROM utf8_ranked {predicate} ORDER BY name {name_direction} NULLS {null_order}, suffix {suffix_direction} NULLS {null_order}, id ASC LIMIT 73 OFFSET 19"
                    );
                    let plan = bound_plan(&statement, &manager);
                    let pool = QueryMemoryPool::new("global-topn-multi-utf8", 64 << 20).unwrap();
                    let mut local =
                        crate::planner::plan_query_with_memory(&plan, &manager, &pool).unwrap();
                    let local_batches = drain(local.operator.as_mut());
                    let schema = local_batches[0].schema();
                    let expected = arrow::compute::concat_batches(&schema, &local_batches).unwrap();
                    drop(local);
                    assert_eq!(expected.num_rows(), 73);
                    for workers in [3, 17, 40] {
                        let actual =
                            execute_distributed(&statement, &plan, &manager, workers, &pool)
                                .unwrap();
                        let actual = arrow::compute::concat_batches(&schema, &actual).unwrap();
                        assert_eq!(actual, expected, "{statement}, workers={workers}");
                        assert_eq!(pool.snapshot().current_bytes, 0);
                    }
                }
            }
        }
    }
    let _ = std::fs::remove_dir_all(directory);
}
