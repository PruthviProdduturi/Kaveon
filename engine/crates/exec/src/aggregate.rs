mod weighted;
use crate::number::{NumberTotal, is_number};
use ahash::{AHashMap, AHashSet};
use arrow::array::{
    Array, ArrayRef, AsArray, BinaryArray, BinaryBuilder, BooleanArray, Float64Array, Int32Array,
    Int32DictionaryArray, Int64Array, StringArray, StringViewArray, UInt8Array, UInt64Array,
};
use arrow::datatypes::{DataType, Field, Float64Type, Int32Type, Int64Type, Schema, SchemaRef};
use arrow::ipc::reader::StreamReader;
use arrow::ipc::writer::StreamWriter;
use arrow::record_batch::RecordBatch;
use kaveon_core::{
    BatchOperator, HllSketch, KaveonError, KllSketch, MemoryReservation, OperatorMemoryAccount,
    Percentiles, QueryMemoryPool, Result,
};
use kaveon_storage::ColumnReadProfile;
use std::collections::{HashMap, HashSet, hash_map::Entry};
pub use weighted::PercentileSketch;

use crate::columnar_aggregate::{self, ColumnarGroups};
use std::io::Cursor;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

const AGGREGATE_METRICS_RESOURCE: &str = "kaveon.exec.aggregate-metrics.v1";
const QUERY_FLOAT_SUM_INPUT_ORDER_RESOURCE: &str = "kaveon.exec.float-sum-input-order.v1";

/// Mark a query that must accumulate floating SUM/AVG values row by row.
pub fn set_query_float_sum_input_order(pool: &QueryMemoryPool) -> Result<()> {
    pool.shared_resource(QUERY_FLOAT_SUM_INPUT_ORDER_RESOURCE, || Ok(()))?;
    Ok(())
}

/// Whether this query requires row-wise floating SUM/AVG accumulation.
pub fn query_float_sum_input_order(pool: Option<&QueryMemoryPool>) -> Result<bool> {
    let Some(pool) = pool else {
        return Ok(false);
    };
    Ok(pool
        .shared_resource_if_present::<()>(QUERY_FLOAT_SUM_INPUT_ORDER_RESOURCE)?
        .is_some())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AggregateMetricsSnapshot {
    pub input_rows: u64,
    pub groups_created: u64,
    pub distinct_values_admitted: u64,
    /// Rows the grouped partial stage read, in either mode.
    pub partial_input_rows: u64,
    /// Partial rows the grouped partial stage handed to the exchange.
    pub partial_output_rows: u64,
    /// Rows the partial stage passed through as their own partial rows,
    /// having found it reduced nothing.
    pub partial_passthrough_rows: u64,
}

impl AggregateMetricsSnapshot {
    /// Partial rows out per row in, over the grouped partial stage: 1.0
    /// when the partial reduced nothing; None when no grouped partial ran.
    #[must_use]
    pub fn partial_reduction(&self) -> Option<f64> {
        (self.partial_input_rows > 0)
            .then(|| self.partial_output_rows as f64 / self.partial_input_rows as f64)
    }
}

#[derive(Default)]
pub struct AggregateMetrics {
    input_rows: AtomicU64,
    groups_created: AtomicU64,
    distinct_values_admitted: AtomicU64,
    partial_input_rows: AtomicU64,
    partial_output_rows: AtomicU64,
    partial_passthrough_rows: AtomicU64,
}

impl AggregateMetrics {
    #[must_use]
    pub fn snapshot(&self) -> AggregateMetricsSnapshot {
        AggregateMetricsSnapshot {
            input_rows: self.input_rows.load(Ordering::Acquire),
            groups_created: self.groups_created.load(Ordering::Acquire),
            distinct_values_admitted: self.distinct_values_admitted.load(Ordering::Acquire),
            partial_input_rows: self.partial_input_rows.load(Ordering::Acquire),
            partial_output_rows: self.partial_output_rows.load(Ordering::Acquire),
            partial_passthrough_rows: self.partial_passthrough_rows.load(Ordering::Acquire),
        }
    }

    /// One round of a grouped partial: `rows` in, `output` partial rows
    /// out, `passed_through` of the rows encoded without aggregation.
    pub fn record_partial_round(&self, rows: u64, output: u64, passed_through: u64) {
        self.partial_input_rows.fetch_add(rows, Ordering::Relaxed);
        self.partial_output_rows
            .fetch_add(output, Ordering::Relaxed);
        self.partial_passthrough_rows
            .fetch_add(passed_through, Ordering::Relaxed);
    }
}

pub fn aggregate_metrics(memory: &QueryMemoryPool) -> Result<Arc<AggregateMetrics>> {
    memory.shared_resource(AGGREGATE_METRICS_RESOURCE, || {
        Ok(AggregateMetrics::default())
    })
}

const AGGREGATE_STATE_VERSION_KEY: &str = "kaveon.aggregate_state.version";
const AGGREGATE_STATE_VERSION: &str = "3";
const GROUPED_STATE_VERSION_KEY: &str = "kaveon.grouped_aggregate_state.version";
const GROUPED_STATE_VERSION: &str = "4";
#[path = "compact_state.rs"]
pub(crate) mod compact_state;
const GROUPED_KEY_TYPES: &str = "kaveon.grouped_aggregate_state.key_types";
const GROUPED_OUTPUT_TYPES: &str = "kaveon.grouped_aggregate_state.output_types";
const AGGREGATE_RESERVATION_SLAB_BYTES: u64 = 64 * 1024;
/// Maximum materialized value for one unordered `STRING_AGG` group.
///
/// This keeps distributed partial states bounded even when a source contains
/// an unexpectedly large number of values.  Ordered and spill-aware string
/// aggregation remains a separate qualification item.
const MAX_STRING_AGG_BYTES: usize = 16 * 1024 * 1024;
const MAX_ORDERED_STRING_AGG_VALUES: usize = 1_000_000;
/// Conservative per-group retained-state ceiling for ARRAY_AGG. The charged
/// estimate includes ordering keys, values, string payloads, and vector growth.
const MAX_ARRAY_AGG_STATE_BYTES: u64 = 16 * 1024 * 1024;
/// Bound an order descriptor by the same per-group budget used for retained
/// ARRAY_AGG values. Four AggregateValue slots per key is the conservative
/// charged size used by `array_agg_pair_bytes`; this replaces an arbitrary
/// 16-key SQL compatibility limit while keeping malformed state allocation
/// bounded.
const MAX_ARRAY_AGG_ORDER_KEYS: usize =
    MAX_ARRAY_AGG_STATE_BYTES as usize / (std::mem::size_of::<AggregateValue>() * 4);
const STATE_SUM: u8 = 1;
const STATE_COUNT: u8 = 2;
const STATE_MIN: u8 = 3;
const STATE_MAX: u8 = 4;
const STATE_AVG: u8 = 5;
const STATE_COUNT_DISTINCT: u8 = 6;
const STATE_DECIMAL_SUM: u8 = 9;
const STATE_DECIMAL_AVG: u8 = 30;
const STATE_INTEGER_SUM: u8 = 10;
const STATE_INTEGER_MIN: u8 = 11;
const STATE_INTEGER_MAX: u8 = 12;
const STATE_INTEGER_SUM_DISTINCT: u8 = 13;
const STATE_UTF8_MIN: u8 = 15;
const STATE_UTF8_MAX: u8 = 16;
const STATE_APPROX_DISTINCT: u8 = 17;
const STATE_APPROX_PERCENTILE: u8 = 18;
const STATE_DISTINCT_SKETCH: u8 = 19;
const STATE_COLUMN_PROFILE: u8 = 20;
const STATE_TRINO_HLL: u8 = 31;
const STATE_MERGE_HLL: u8 = compact_state::TAG_MERGE_HLL;
const STATE_STRING_AGG: u8 = 21;
const STATE_STRING_AGG_ORDERED: u8 = 22;
pub(crate) const VALUE_BOOL: u8 = 1;
pub(crate) const VALUE_INT32: u8 = 2;
pub(crate) const VALUE_INT64: u8 = 3;
pub(crate) const VALUE_UTF8: u8 = 4;
const VALUE_FLOAT64_BITS: u8 = 5;
const VALUE_UINT64: u8 = 6;
// Fixed-width exact-distinct state payloads use a magic prefix so the decoder
// can distinguish them from the legacy count/length-prefixed representation.
// The prefix's little-endian value is far larger than a valid legacy element
// count for any realistically sized payload.
const DISTINCT_FIXED_MAGIC: &[u8; 8] = b"KVDST\0\0\x01";
const VALUE_BINARY: u8 = 8;
const VALUE_DECIMAL128: u8 = 7;
pub(crate) const VALUE_NULL: u8 = 0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AggFunc {
    Sum,
    Count,
    Min,
    Max,
    BitwiseAnd,
    BitwiseOr,
    BitwiseXor,
    Histogram,
    MapAgg,
    MapUnion,
    MultimapAgg,
    MinBy,
    MaxBy,
    Corr,
    CovarPop,
    CovarSamp,
    GeometricMean,
    Skewness,
    Kurtosis,
    RegrSlope,
    RegrIntercept,
    BoolAnd,
    BoolOr,
    Avg,
    StddevPop,
    StddevSamp,
    VariancePop,
    VarianceSamp,
    StringAgg,
    ArrayAgg,
    /// `APPROX_COUNT_DISTINCT`: a HyperLogLog sketch over the column at the
    /// statistics precision; the result is its estimate, within
    /// [`HllSketch::standard_error`] of the exact count.
    ApproxDistinct,
    /// `APPROX_SET`: Trino's serialized HyperLogLog result, base64 encoded.
    ApproxSet,
    MergeHll,
    /// `APPROX_PERCENTILE`: a KLL sketch over the column at the statistics
    /// `k`; the result is the value at each asked fraction, whose true rank
    /// is within [`KllSketch::rank_error`] of it.
    ApproxPercentile,
    /// Space-Saving sketch returning the approximate most frequent values.
    ApproxMostFrequent,
    /// `APPROX_COUNT_DISTINCT_STATE`: the same HyperLogLog sketch, answered
    /// as itself — its compact bytes, base64 — so a client, or `ANALYZE`,
    /// merges it with others.
    ApproxDistinctState,
    /// `COLUMN_STATISTICS`: the column's profile over the rows aggregated —
    /// null count, exact bounds, the distinct-count and quantile sketches
    /// — as the JSON the statistics document holds per column
    /// ([`ColumnReadProfile`]); `ANALYZE`'s full read as a statement.
    ColumnStatistics,
}

impl AggFunc {
    /// Whether the result is an estimate from a sketch.
    pub const fn is_approximate(self) -> bool {
        matches!(
            self,
            Self::ApproxDistinct | Self::ApproxPercentile | Self::ApproxMostFrequent
        )
    }

    /// Whether the state is a sketch folded whole arrays at a time: the
    /// approximate functions and the state-returning ones.
    pub const fn is_sketched(self) -> bool {
        matches!(
            self,
            Self::ApproxDistinct
                | Self::ApproxSet
                | Self::MergeHll
                | Self::ApproxPercentile
                | Self::ApproxDistinctState
                | Self::ColumnStatistics
        )
    }
}

#[derive(Debug, Clone)]
pub struct AggExpr {
    pub func: AggFunc,
    pub column: String,
    pub alias: Option<String>,
    pub distinct: bool,
    /// For `ApproxPercentile`: the fractions and whether they answer as
    /// one list.
    pub percentiles: Option<Percentiles>,
    pub approx_most_frequent: Option<kaveon_core::ApproxMostFrequentConfig>,
    /// None indicates an out-of-range request. Boolean and unknown inputs
    /// do not use the error bound, so validation needs the input type.
    pub hll_precision: Option<u8>,
    pub sql_hll: bool,
    /// Literal separator for bounded unordered STRING_AGG.
    pub delimiter: Option<String>,
    /// `Some(descending)` for bounded ordered `STRING_AGG WITHIN GROUP`.
    pub string_agg_order_desc: Option<bool>,
    /// Ordered ARRAY_AGG's input sort key and null placement, encoded as a
    /// resolved input column name plus direction flags.
    pub array_agg_order_by: Option<Vec<(String, bool, bool)>>,
    /// Resolved BOOLEAN input column for ARRAY_AGG FILTER. Applied only while
    /// consuming raw rows; partial-state merges do not carry this predicate.
    pub array_agg_filter: Option<String>,
}

impl AggExpr {
    pub fn new(func: AggFunc, column: impl Into<String>) -> Self {
        Self {
            func,
            column: column.into(),
            alias: None,
            distinct: false,
            percentiles: None,
            approx_most_frequent: None,
            hll_precision: Some(kaveon_core::sketch::HLL_DEFAULT_PRECISION),
            sql_hll: false,
            delimiter: None,
            string_agg_order_desc: None,
            array_agg_order_by: None,
            array_agg_filter: None,
        }
    }

    /// `APPROX_PERCENTILE(column, …)` over the given fractions.
    pub fn approx_percentile(column: impl Into<String>, percentiles: Percentiles) -> Self {
        Self {
            percentiles: Some(percentiles),
            ..Self::new(AggFunc::ApproxPercentile, column)
        }
    }

    pub fn approx_most_frequent(
        column: impl Into<String>,
        config: kaveon_core::ApproxMostFrequentConfig,
    ) -> Self {
        Self {
            approx_most_frequent: Some(config),
            ..Self::new(AggFunc::ApproxMostFrequent, column)
        }
    }

    pub fn distinct(mut self) -> Self {
        self.distinct = true;
        self
    }

    /// Whether this aggregate needs a distinct-value state while executing.
    /// DISTINCT is semantically redundant for MIN/MAX, so those expressions
    /// can use the regular extrema state and retain the vectorized fast path.
    pub fn needs_distinct_state(&self) -> bool {
        self.distinct && !matches!(self.func, AggFunc::Min | AggFunc::Max)
    }

    pub fn with_alias(mut self, alias: impl Into<String>) -> Self {
        self.alias = Some(alias.into());
        self
    }

    pub fn output_name(&self) -> String {
        if let Some(ref alias) = self.alias {
            return alias.clone();
        }
        let func_name = match self.func {
            AggFunc::Sum => "sum",
            AggFunc::Count => "count",
            AggFunc::Min => "min",
            AggFunc::Max => "max",
            AggFunc::BitwiseAnd => "bitwise_and_agg",
            AggFunc::BitwiseOr => "bitwise_or_agg",
            AggFunc::BitwiseXor => "bitwise_xor_agg",
            AggFunc::Histogram => "histogram",
            AggFunc::MapAgg => "map_agg",
            AggFunc::MapUnion => "map_union",
            AggFunc::MultimapAgg => "multimap_agg",
            AggFunc::MinBy => "min_by",
            AggFunc::MaxBy => "max_by",
            AggFunc::Corr => "corr",
            AggFunc::CovarPop => "covar_pop",
            AggFunc::CovarSamp => "covar_samp",
            AggFunc::GeometricMean => "geometric_mean",
            AggFunc::Skewness => "skewness",
            AggFunc::Kurtosis => "kurtosis",
            AggFunc::RegrSlope => "regr_slope",
            AggFunc::RegrIntercept => "regr_intercept",
            AggFunc::BoolAnd => "bool_and",
            AggFunc::BoolOr => "bool_or",
            AggFunc::Avg => "avg",
            AggFunc::StddevPop => "stddev_pop",
            AggFunc::StddevSamp => "stddev_samp",
            AggFunc::VariancePop => "var_pop",
            AggFunc::VarianceSamp => "var_samp",
            AggFunc::StringAgg => "string_agg",
            AggFunc::ArrayAgg => "array_agg",
            AggFunc::ApproxDistinct => "approx_count_distinct",
            AggFunc::ApproxSet => "approx_set",
            AggFunc::MergeHll => "merge",
            AggFunc::ApproxPercentile => "approx_percentile",
            AggFunc::ApproxMostFrequent => "approx_most_frequent",
            AggFunc::ApproxDistinctState => "approx_count_distinct_state",
            AggFunc::ColumnStatistics => "column_statistics",
        };
        format!("{func_name}_{}", self.column)
    }

    /// The result type the function itself fixes; the input-typed
    /// functions (SUM, MIN, MAX) answer in the input's type through
    /// [`aggregate_output_types`].
    pub fn output_type(&self) -> DataType {
        match self.func {
            AggFunc::BitwiseAnd => DataType::Int64,
            AggFunc::BitwiseOr => DataType::Int64,
            AggFunc::BitwiseXor => DataType::Int64,
            AggFunc::BoolAnd | AggFunc::BoolOr => DataType::Boolean,
            AggFunc::Count => DataType::Int64,
            // Trino exposes APPROX_DISTINCT as signed BIGINT. Keep the
            // estimate accumulator unsigned internally, then range-check at
            // the public output boundary.
            AggFunc::ApproxDistinct => DataType::Int64,
            AggFunc::StringAgg => DataType::Utf8,
            AggFunc::ApproxMostFrequent => aggregate_map_type(DataType::Null, DataType::Int64),
            // `aggregate_output_types` replaces this schema-free placeholder
            // with List<the input argument type> before constructing output.
            AggFunc::ArrayAgg => DataType::List(Arc::new(Field::new("item", DataType::Null, true))),
            AggFunc::ApproxDistinctState
            | AggFunc::ApproxSet
            | AggFunc::MergeHll
            | AggFunc::ColumnStatistics => DataType::Utf8,
            AggFunc::ApproxPercentile if self.percentiles.as_ref().is_some_and(|p| p.list) => {
                percentile_list_type()
            }
            _ => DataType::Float64,
        }
    }

    /// The percentiles an `ApproxPercentile` answers; an error for any
    /// other function or an unset list.
    fn percentiles(&self) -> Result<&Percentiles> {
        self.percentiles
            .as_ref()
            .filter(|_| matches!(self.func, AggFunc::ApproxPercentile))
            .ok_or_else(|| exec_err("APPROX_PERCENTILE requires its percentiles"))
    }
}

/// The result type of `APPROX_PERCENTILE(col, ARRAY[…])`: a list of
/// doubles, one per fraction, in the order written.
pub fn percentile_list_type() -> DataType {
    DataType::List(Arc::new(Field::new("item", DataType::Float64, true)))
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AggregateValue {
    Binary(Vec<u8>),
    Null,
    Bool(bool),
    Int32(i32),
    Int64(i64),
    UInt64(u64),
    Decimal128(i128, i8),
    Utf8(String),
    Float64Bits(u64),
}

type DistinctSet = AHashSet<AggregateValue>;
#[derive(Debug, Clone, PartialEq)]
pub enum AggregateState {
    Sum {
        sum: f64,
        count: u64,
    },
    DecimalSum {
        sum: i128,
        count: u64,
        scale: i8,
    },
    DecimalAvg {
        sum: i128,
        count: u64,
        scale: i8,
    },
    Exact {
        function: AggFunc,
        scale: Option<i8>,
        value: Option<i128>,
        distinct: Option<DistinctSet>,
    },
    IntegerSum {
        sum: i128,
        count: u64,
    },
    IntegerMin(Option<i64>),
    IntegerMax(Option<i64>),
    IntegerSumDistinct(DistinctSet),
    Count(u64),
    Min(Option<f64>),
    Max(Option<f64>),
    Histogram(Histogram),
    ApproxMostFrequent(ApproxMostFrequent),
    MapAgg(MapAgg),
    MultimapAgg(MultimapAgg),
    Interval(IntervalTotal),
    Number(Box<NumberTotal>),
    Keyed(KeyedExtreme),
    Distribution(DistributionState),
    Regression(RegressionState),
    BitwiseAnd(Option<i64>),
    BitwiseOr(Option<i64>),
    BitwiseXor(Option<i64>),
    BoolAnd(Option<bool>),
    BoolOr(Option<bool>),
    Utf8Min(Option<String>),
    Utf8Max(Option<String>),
    StringAgg {
        value: Option<String>,
        delimiter: String,
        /// Ordered mode keeps values until finalization so partial merges
        /// can sort globally rather than depending on worker arrival order.
        ordered_values: Option<Vec<String>>,
        ordered_desc: Option<bool>,
    },
    ArrayAgg {
        values: Vec<(Vec<AggregateValue>, AggregateValue)>,
        accounted_bytes: u64,
        ordering: Vec<(bool, bool)>,
        distinct_values: Option<Box<DistinctSet>>,
    },
    Avg {
        sum: f64,
        count: u64,
    },
    /// Welford/Chan state for population/sample standard deviation and
    /// variance. `m2` is the sum of squared deviations from `mean`.
    Moments {
        function: AggFunc,
        count: u64,
        mean: f64,
        m2: f64,
    },
    /// Boxed so the common, non-DISTINCT `Moments` variant keeps its original
    /// inline footprint. The set is retained for exact partial deduplication.
    MomentsDistinct(Box<MomentsDistinctState>),
    CountDistinct(DistinctSet),
    SumDistinct(DistinctSet),
    AvgDistinct(DistinctSet),
    /// `APPROX_COUNT_DISTINCT`: the HyperLogLog sketch of the values seen.
    ApproxDistinct(HllSketch),
    /// `APPROX_SET`: Trino/Airlift HyperLogLog, returned as opaque base64.
    TrinoHyperLogLog(kaveon_core::trino_hll::TrinoHyperLogLog),
    /// None means no non-null input. A present sketch can have cardinality zero.
    MergeHll(Option<kaveon_core::trino_hll::TrinoHyperLogLog>),
    /// `APPROX_PERCENTILE`: the KLL sketch of the values seen and what it
    /// answers, carried with the state so a merged group finalises on its
    /// own.
    ApproxPercentile {
        sketch: PercentileSketch,
        percentiles: Percentiles,
    },
    /// `APPROX_COUNT_DISTINCT_STATE`: the HyperLogLog sketch of the values
    /// seen, answered as its bytes.
    DistinctSketch(HllSketch),
    /// `COLUMN_STATISTICS`: the column's profile over the values seen,
    /// answered as its JSON. Untyped until the first array folds in (the
    /// quantile sketch exists for a column on a number line); an untyped
    /// profile that saw nothing merges as the identity.
    ColumnReadProfile(Box<ColumnReadProfile>),
}

/// Decimal AVG keeps its sum in the input scale and rounds the quotient back
/// to that scale, matching Trino's decimal AVG contract (half away from zero).
fn rounded_decimal_average(sum: i128, count: u64) -> Result<i128> {
    if count == 0 {
        return Err(exec_err("decimal AVG requires a non-zero count"));
    }
    let denominator = i128::from(count);
    let quotient = sum / denominator;
    let remainder = sum % denominator;
    if remainder
        .abs()
        .checked_mul(2)
        .is_some_and(|twice| twice >= denominator)
    {
        quotient
            .checked_add(if sum.is_negative() { -1 } else { 1 })
            .ok_or_else(|| exec_err("decimal AVG result overflow"))
    } else {
        Ok(quotient)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct MomentsDistinctState {
    pub function: AggFunc,
    pub count: u64,
    pub mean: f64,
    pub m2: f64,
    pub values: DistinctSet,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GroupedAggregateState {
    pub group_keys: Vec<AggregateValue>,
    pub states: Vec<AggregateState>,
}

pub fn aggregate_output_types(aggregates: &[AggExpr], input: &SchemaRef) -> Result<Vec<DataType>> {
    aggregates
        .iter()
        .map(|agg| {
            if matches!(agg.func, AggFunc::Sum | AggFunc::Avg)
                && let Ok(field) = input.field_with_name(&agg.column)
                && (interval_type(field.data_type()) || is_number(field.data_type()))
            {
                if agg.distinct {
                    return Err(exec_err(
                        "DISTINCT interval and NUMBER aggregates are unsupported",
                    ));
                }
                return Ok(field.data_type().clone());
            }
            if agg.func == AggFunc::MapUnion {
                let ty = input.field_with_name(&agg.column)?.data_type();
                if ty == &DataType::Null {
                    return Ok(aggregate_map_type(DataType::Null, DataType::Null));
                }
                if let DataType::Map(entry, _) = ty
                    && let DataType::Struct(fields) = entry.data_type()
                    && fields.len() == 2
                {
                    let key = execution_data_type(fields[0].data_type());
                    let value = execution_data_type(fields[1].data_type());
                    if [&key, &value].iter().all(|t| {
                        array_agg_scalar_type(t) || matches!(**t, DataType::Null | DataType::Date32)
                    }) {
                        return Ok(aggregate_map_type(key, value));
                    }
                }
                return Err(KaveonError::FunctionNotFound(
                    "map_union requires a map with supported scalar keys and values".into(),
                ));
            }
            if agg.func == AggFunc::ApproxMostFrequent {
                let input_type =
                    execution_data_type(input.field_with_name(&agg.column)?.data_type());
                let key_type = match input_type {
                    DataType::Int32 | DataType::Int64 => DataType::Int64,
                    DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => DataType::Utf8,
                    _ => {
                        return Err(KaveonError::FunctionNotFound(
                            "APPROX_MOST_FREQUENT requires an integer or VARCHAR input".into(),
                        ));
                    }
                };
                return Ok(aggregate_map_type(key_type, DataType::Int64));
            }
            if matches!(agg.func, AggFunc::MapAgg | AggFunc::MultimapAgg) {
                if let DataType::Struct(fields) = input.field_with_name(&agg.column)?.data_type()
                    && fields.len() == 2
                {
                    let key = execution_data_type(fields[0].data_type());
                    let value = execution_data_type(fields[1].data_type());
                    if [&key, &value].iter().all(|t| {
                        array_agg_scalar_type(t)
                            || matches!(**t, DataType::Null | DataType::Date32 | DataType::Float32)
                    }) {
                        // Histogram input shares the serialized pair state but
                        // keeps repeated observations in encounter order.
                        if agg.func == AggFunc::MultimapAgg && fields[0].name() == "histogram_value"
                        {
                            return Ok(DataType::List(Arc::new(Field::new(
                                "item",
                                DataType::Struct(
                                    vec![
                                        Field::new("histogram_value", key, true),
                                        Field::new("weight", value, true),
                                    ]
                                    .into(),
                                ),
                                true,
                            ))));
                        }
                        let value = if agg.func == AggFunc::MultimapAgg {
                            DataType::List(Arc::new(Field::new("item", value, true)))
                        } else {
                            value
                        };
                        return Ok(aggregate_map_type(key, value));
                    }
                }
                return Err(exec_err("MAP_AGG requires a supported key and value"));
            }
            if agg.func == AggFunc::Histogram {
                let key = execution_data_type(input.field_with_name(&agg.column)?.data_type());
                if !array_agg_scalar_type(&key) {
                    return Err(exec_err(format!("unsupported histogram key: {key}")));
                }
                return Ok(histogram_type(key));
            }
            if agg.func == AggFunc::ApproxMostFrequent {
                let config = agg.approx_most_frequent.ok_or_else(|| {
                    exec_err("APPROX_MOST_FREQUENT requires buckets and capacity")
                })?;
                config.validate()?;
                let key = logical_data_type(input.field_with_name(&agg.column)?.data_type());
                return match key {
                    DataType::Int32 | DataType::Int64 => Ok(histogram_type(DataType::Int64)),
                    DataType::Utf8 | DataType::Utf8View | DataType::LargeUtf8 => {
                        Ok(histogram_type(DataType::Utf8))
                    }
                    _ => Err(KaveonError::FunctionNotFound(format!(
                        "APPROX_MOST_FREQUENT supports BIGINT and VARCHAR values, got {key}"
                    ))),
                };
            }
            if matches!(agg.func, AggFunc::MinBy | AggFunc::MaxBy) {
                if let DataType::Struct(fields) = input.field_with_name(&agg.column)?.data_type()
                    && fields.len() == 2
                    && fields.iter().all(|f| {
                        f.data_type() == &DataType::Null
                            || array_agg_scalar_type(&execution_data_type(f.data_type()))
                            || matches!(f.data_type(), DataType::Date32 | DataType::Float32)
                    })
                {
                    return Ok(execution_data_type(fields[0].data_type()));
                }
                return Err(exec_err(
                    "MIN_BY/MAX_BY requires a supported value and order key",
                ));
            }
            if matches!(
                agg.func,
                AggFunc::Corr
                    | AggFunc::CovarPop
                    | AggFunc::CovarSamp
                    | AggFunc::RegrSlope
                    | AggFunc::RegrIntercept
            ) {
                let field = input.field_with_name(&agg.column)?;
                if let DataType::Struct(fields) = field.data_type()
                    && fields.len() == 2
                    && fields[0].data_type() == fields[1].data_type()
                    && matches!(fields[0].data_type(), DataType::Float32 | DataType::Float64)
                {
                    return Ok(fields[0].data_type().clone());
                }
                return Err(exec_err("regression requires a typed numeric pair"));
            }
            if matches!(agg.func, AggFunc::ArrayAgg) {
                let field = input.field_with_name(&agg.column).map_err(|_| {
                    exec_err(format!("aggregate column '{}' not in input", agg.column))
                })?;
                let item = logical_data_type(field.data_type());
                if !array_agg_scalar_type(item) {
                    return Err(exec_err(format!(
                        "ARRAY_AGG does not support values of type {item}"
                    )));
                }
                if let Some(order_keys) = &agg.array_agg_order_by {
                    if order_keys.len() > MAX_ARRAY_AGG_ORDER_KEYS {
                        return Err(exec_err(format!(
                            "ARRAY_AGG supports at most {MAX_ARRAY_AGG_ORDER_KEYS} ordering keys"
                        )));
                    }
                    for (order_column, _, _) in order_keys {
                        let order = input.field_with_name(order_column).map_err(|_| {
                            exec_err(format!(
                                "ARRAY_AGG order column '{order_column}' not in input"
                            ))
                        })?;
                        if !array_agg_scalar_type(logical_data_type(order.data_type())) {
                            return Err(exec_err(format!(
                                "ARRAY_AGG does not support order keys of type {}",
                                order.data_type()
                            )));
                        }
                    }
                }
                return Ok(DataType::List(Arc::new(Field::new(
                    "item",
                    item.clone(),
                    true,
                ))));
            }
            if matches!(
                agg.func,
                AggFunc::BitwiseAnd | AggFunc::BitwiseOr | AggFunc::BitwiseXor
            ) {
                let field = input.field_with_name(&agg.column)?;
                if !logical_data_type(field.data_type()).is_signed_integer() {
                    return Err(exec_err("bitwise aggregates require signed integers"));
                }
                return Ok(DataType::Int64);
            }
            if matches!(agg.func, AggFunc::BoolAnd | AggFunc::BoolOr) {
                return Ok(DataType::Boolean);
            }
            if agg.func == AggFunc::ApproxPercentile {
                let field = input.field_with_name(&agg.column)?;
                return Ok(percentile_output_type(
                    field.data_type(),
                    agg.percentiles()?.list,
                ));
            }
            if agg.func.is_sketched() {
                return Ok(agg.output_type());
            }
            if let Ok(field) = input.field_with_name(&agg.column)
                && matches!(
                    logical_data_type(field.data_type()),
                    DataType::Int32 | DataType::Int64
                )
            {
                let data_type = logical_data_type(field.data_type());
                match agg.func {
                    AggFunc::Sum => return Ok(DataType::Int64),
                    AggFunc::Min | AggFunc::Max => return Ok(data_type.clone()),
                    _ => {}
                }
            }
            // Trino preserves REAL's result type for its numeric aggregates.
            // The accumulator remains f64 internally; the result is narrowed
            // only when the output batch is materialized.
            if let Ok(field) = input.field_with_name(&agg.column)
                && logical_data_type(field.data_type()) == &DataType::Float32
                && matches!(
                    agg.func,
                    AggFunc::GeometricMean
                        | AggFunc::Sum
                        | AggFunc::Avg
                        | AggFunc::Min
                        | AggFunc::Max
                )
            {
                return Ok(DataType::Float32);
            }
            if let Ok(field) = input.field_with_name(&agg.column) {
                let data_type = logical_data_type(field.data_type());
                if matches!(agg.func, AggFunc::StringAgg)
                    && matches!(
                        data_type,
                        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
                    )
                {
                    return Ok(DataType::Utf8);
                }
                if matches!(agg.func, AggFunc::Min | AggFunc::Max)
                    && matches!(
                        data_type,
                        DataType::Utf8
                            | DataType::LargeUtf8
                            | DataType::Utf8View
                            | DataType::Date32
                            | DataType::Timestamp(_, _)
                    )
                {
                    return Ok(execution_data_type(data_type));
                }
                if matches!(agg.func, AggFunc::Sum | AggFunc::Min | AggFunc::Max)
                    && data_type == &DataType::UInt64
                {
                    return Ok(DataType::UInt64);
                }
                if matches!(agg.func, AggFunc::Min | AggFunc::Max)
                    && matches!(data_type, DataType::Decimal128(_, _))
                {
                    return Ok(data_type.clone());
                }
            }
            if matches!(agg.func, AggFunc::Sum)
                && let Ok(field) = input.field_with_name(&agg.column)
                && let DataType::Decimal128(_, scale) = logical_data_type(field.data_type())
            {
                return Ok(DataType::Decimal128(38, *scale));
            }
            if matches!(agg.func, AggFunc::Avg)
                && let Ok(field) = input.field_with_name(&agg.column)
                && let DataType::Decimal128(precision, scale) = logical_data_type(field.data_type())
            {
                return Ok(DataType::Decimal128(*precision, *scale));
            }
            Ok(agg.output_type())
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq)]
pub enum FinalAggregateValue {
    Number(Option<String>),
    Interval(IntervalTotal),
    Null,
    Histogram(Vec<(AggregateValue, i64)>),
    MapAgg(Vec<(AggregateValue, AggregateValue)>),
    Count(u64),
    Numeric(Option<f64>),
    Boolean(Option<bool>),
    Decimal(Option<i128>, i8),
    Integer(Option<i128>),
    Utf8(Option<String>),
    /// `APPROX_PERCENTILE(col, ARRAY[…])`: one value per fraction; `None`
    /// for the whole list when no value was seen.
    NumericList(Option<Vec<Option<f64>>>),
    /// A typed ARRAY_AGG result. Null elements are retained; `None` means
    /// the aggregate saw no rows.
    ArrayList(Option<Vec<AggregateValue>>),
}

fn array_agg_scalar_type(data_type: &DataType) -> bool {
    matches!(
        data_type,
        DataType::Boolean
            | DataType::Int32
            | DataType::Int64
            | DataType::Decimal128(_, _)
            | DataType::Float64
            | DataType::Utf8
    )
}

fn compare_array_agg_keys(
    left: &[AggregateValue],
    right: &[AggregateValue],
    ordering: &[(bool, bool)],
) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    for ((left, right), (ascending, nulls_first)) in left.iter().zip(right).zip(ordering) {
        let comparison = compare_array_agg_scalar(left, right, *ascending, *nulls_first);
        if comparison != Ordering::Equal {
            return comparison;
        }
    }
    Ordering::Equal
}

fn compare_array_agg_scalar(
    left: &AggregateValue,
    right: &AggregateValue,
    ascending: bool,
    nulls_first: bool,
) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (left, right) {
        (AggregateValue::Null, AggregateValue::Null) => Ordering::Equal,
        (AggregateValue::Null, _) => {
            if nulls_first {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        }
        (_, AggregateValue::Null) => {
            if nulls_first {
                Ordering::Greater
            } else {
                Ordering::Less
            }
        }
        _ => {
            let ordering = match (left, right) {
                (AggregateValue::Bool(a), AggregateValue::Bool(b)) => a.cmp(b),
                (AggregateValue::Int32(a), AggregateValue::Int32(b)) => a.cmp(b),
                (AggregateValue::Int64(a), AggregateValue::Int64(b)) => a.cmp(b),
                (AggregateValue::UInt64(a), AggregateValue::UInt64(b)) => a.cmp(b),
                (
                    AggregateValue::Decimal128(a, left_scale),
                    AggregateValue::Decimal128(b, right_scale),
                ) if left_scale == right_scale => a.cmp(b),
                (AggregateValue::Binary(a), AggregateValue::Binary(b)) => a.cmp(b),
                (AggregateValue::Utf8(a), AggregateValue::Utf8(b)) => a.cmp(b),
                (AggregateValue::Float64Bits(a), AggregateValue::Float64Bits(b)) => {
                    f64::from_bits(*a).total_cmp(&f64::from_bits(*b))
                }
                _ => Ordering::Equal, // rejected by typed input validation
            };
            if ascending {
                ordering
            } else {
                ordering.reverse()
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct FinalizedAggregateGroup {
    pub group_keys: Vec<AggregateValue>,
    pub values: Vec<FinalAggregateValue>,
}

impl AggregateState {
    pub fn new_typed(expression: &AggExpr, output_type: &DataType) -> Self {
        if is_number(output_type) && matches!(expression.func, AggFunc::Sum | AggFunc::Avg) {
            return Self::Number(Box::new(NumberTotal::new(expression.func == AggFunc::Avg)));
        }
        if interval_type(output_type) && matches!(expression.func, AggFunc::Sum | AggFunc::Avg) {
            return Self::Interval(IntervalTotal {
                months: matches!(output_type, DataType::Interval(_)),
                average: expression.func == AggFunc::Avg,
                sum: 0,
                count: 0,
            });
        }
        if matches!(expression.func, AggFunc::MinBy | AggFunc::MaxBy) {
            return Self::Keyed(KeyedExtreme::new(
                expression.func == AggFunc::MaxBy,
                output_type,
            ));
        }
        if matches!(expression.func, AggFunc::ArrayAgg) {
            return Self::new(expression);
        }
        if expression.func.is_sketched() {
            return Self::new(expression);
        }
        if output_type == &DataType::UInt64 && !matches!(expression.func, AggFunc::Count)
            || matches!(output_type, DataType::Decimal128(_, _))
                && (expression.distinct || matches!(expression.func, AggFunc::Min | AggFunc::Max))
        {
            return Self::Exact {
                function: expression.func,
                scale: match output_type {
                    DataType::Decimal128(_, scale) => Some(*scale),
                    _ => None,
                },
                value: None,
                distinct: (expression.distinct
                    && matches!(expression.func, AggFunc::Sum | AggFunc::Avg))
                .then(DistinctSet::new),
            };
        }
        if matches!(
            output_type,
            DataType::Int32 | DataType::Int64 | DataType::Date32 | DataType::Timestamp(_, _)
        ) {
            return match (expression.func, expression.distinct) {
                (AggFunc::Sum, false) => Self::IntegerSum { sum: 0, count: 0 },
                (AggFunc::Sum, true) => Self::IntegerSumDistinct(DistinctSet::new()),
                (AggFunc::Min, _) => Self::IntegerMin(None),
                (AggFunc::Max, _) => Self::IntegerMax(None),
                _ => Self::new(expression),
            };
        }
        if matches!(output_type, DataType::Utf8 | DataType::LargeUtf8) {
            return match expression.func {
                AggFunc::Min => Self::Utf8Min(None),
                AggFunc::Max => Self::Utf8Max(None),
                AggFunc::StringAgg => Self::StringAgg {
                    value: None,
                    delimiter: expression.delimiter.clone().unwrap_or_default(),
                    ordered_values: expression.string_agg_order_desc.map(|_| Vec::new()),
                    ordered_desc: expression.string_agg_order_desc,
                },
                _ => Self::new(expression),
            };
        }
        if let DataType::Decimal128(_, scale) = output_type {
            return match expression.func {
                AggFunc::Avg => Self::DecimalAvg {
                    sum: 0,
                    count: 0,
                    scale: *scale,
                },
                _ => Self::DecimalSum {
                    sum: 0,
                    count: 0,
                    scale: *scale,
                },
            };
        }
        Self::new(expression)
    }
    pub fn update_exact(&mut self, input: AggregateValue) -> Result<()> {
        let Self::Exact {
            function,
            scale,
            value,
            distinct,
        } = self
        else {
            return Err(exec_err("expected exact numeric state"));
        };
        let number = match (&input, *scale) {
            (AggregateValue::UInt64(n), None) => *n as i128,
            (AggregateValue::Decimal128(n, actual), Some(expected)) if *actual == expected => *n,
            _ => return Err(exec_err("exact numeric input type mismatch")),
        };
        if let Some(values) = distinct {
            values.insert(input);
            return Ok(());
        }
        *value = Some(match (*function, *value) {
            (AggFunc::Sum, Some(old)) => old
                .checked_add(number)
                .ok_or_else(|| exec_err("exact SUM overflow"))?,
            (AggFunc::Min, Some(old)) => old.min(number),
            (AggFunc::Max, Some(old)) => old.max(number),
            (_, None) => number,
            _ => return Err(exec_err("invalid exact aggregate function")),
        });
        Ok(())
    }
    pub fn exact_result(&self) -> Result<Option<i128>> {
        let Self::Exact {
            function,
            value,
            distinct,
            ..
        } = self
        else {
            return Err(exec_err("expected exact numeric state"));
        };
        if let Some(values) = distinct {
            let mut sum = 0i128;
            for (index, value) in values.iter().enumerate() {
                if index % 1024 == 0 {
                    crate::expr_eval::check_expression_cancelled()?;
                }
                let number = match value {
                    AggregateValue::UInt64(n) => *n as i128,
                    AggregateValue::Decimal128(n, _) => *n,
                    _ => return Err(exec_err("invalid exact distinct value")),
                };
                sum = sum
                    .checked_add(number)
                    .ok_or_else(|| exec_err("exact SUM DISTINCT overflow"))?;
            }
            if values.is_empty() {
                return Ok(None);
            }
            match function {
                AggFunc::Sum => Ok(Some(sum)),
                AggFunc::Avg => rounded_decimal_average(sum, values.len() as u64).map(Some),
                _ => Err(exec_err("invalid exact DISTINCT aggregate function")),
            }
        } else {
            Ok(*value)
        }
    }
    pub fn update_decimal(&mut self, value: i128) -> Result<()> {
        let (sum, count) = match self {
            Self::DecimalSum { sum, count, .. } | Self::DecimalAvg { sum, count, .. } => {
                (sum, count)
            }
            _ => {
                return Err(exec_err(
                    "decimal update requires a decimal aggregate state",
                ));
            }
        };
        *sum = sum
            .checked_add(value)
            .ok_or_else(|| exec_err("decimal aggregate overflow"))?;
        *count = count
            .checked_add(1)
            .ok_or_else(|| exec_err("decimal aggregate count overflow"))?;
        Ok(())
    }
    pub fn update_integer(&mut self, value: i64) -> Result<()> {
        match self {
            Self::IntegerSum { sum, count } => {
                *sum = sum
                    .checked_add(value as i128)
                    .ok_or_else(|| exec_err("integer SUM overflow"))?;
                *count = count
                    .checked_add(1)
                    .ok_or_else(|| exec_err("integer SUM count overflow"))?;
            }
            Self::BitwiseAnd(current) => *current = Some(current.map_or(value, |old| old & value)),
            Self::BitwiseOr(current) => *current = Some(current.map_or(value, |old| old | value)),
            Self::BitwiseXor(current) => *current = Some(current.map_or(value, |old| old ^ value)),
            Self::IntegerMin(current) => {
                *current = Some(current.map_or(value, |old| old.min(value)))
            }
            Self::IntegerMax(current) => {
                *current = Some(current.map_or(value, |old| old.max(value)))
            }
            Self::Moments {
                count, mean, m2, ..
            } => {
                let next_count = count
                    .checked_add(1)
                    .ok_or_else(|| exec_err("statistical aggregate count overflow"))?;
                let value = value as f64;
                let delta = value - *mean;
                *mean += delta / next_count as f64;
                *m2 += delta * (value - *mean);
                *count = next_count;
            }
            Self::MomentsDistinct(state) => {
                insert_moments_distinct(state, AggregateValue::Int64(value))?;
            }
            _ => return Err(exec_err("integer update requires integer aggregate")),
        }
        Ok(())
    }
    pub fn integer_result(&self) -> Result<Option<i128>> {
        match self {
            Self::Keyed(k) => match k.result()? {
                FinalAggregateValue::Integer(value) => Ok(value),
                _ => Err(exec_err("keyed result type mismatch")),
            },
            Self::Count(_) | Self::CountDistinct(_) => Ok(Some(i128::from(self.count_result()?))),
            Self::IntegerSum { sum, count } => Ok((*count > 0).then_some(*sum)),
            Self::BitwiseAnd(value) => Ok(value.map(i128::from)),
            Self::BitwiseOr(value) => Ok(value.map(i128::from)),
            Self::BitwiseXor(value) => Ok(value.map(i128::from)),
            Self::IntegerMin(value) | Self::IntegerMax(value) => Ok(value.map(i128::from)),
            Self::IntegerSumDistinct(values) => {
                let mut sum = 0i128;
                for value in values {
                    let n = match value {
                        AggregateValue::Int32(n) => *n as i128,
                        AggregateValue::Int64(n) => *n as i128,
                        _ => return Err(exec_err("invalid integer SUM DISTINCT value")),
                    };
                    sum = sum
                        .checked_add(n)
                        .ok_or_else(|| exec_err("integer SUM DISTINCT overflow"))?;
                }
                Ok((!values.is_empty()).then_some(sum))
            }
            _ => Err(exec_err("integer result requires integer aggregate")),
        }
    }
    pub fn new(expression: &AggExpr) -> Self {
        match (expression.func, expression.distinct) {
            (AggFunc::Sum, false) => Self::Sum { sum: 0.0, count: 0 },
            (AggFunc::Count, false) => Self::Count(0),
            (AggFunc::Min, false) => Self::Min(None),
            (AggFunc::Max, false) => Self::Max(None),
            (AggFunc::Histogram, false) => Self::Histogram(Histogram::default()),
            (AggFunc::ApproxMostFrequent, false) => {
                Self::ApproxMostFrequent(ApproxMostFrequent::new(
                    expression
                        .approx_most_frequent
                        .expect("aggregate validation requires approx_most_frequent config"),
                ))
            }
            (AggFunc::MapAgg | AggFunc::MapUnion, false) => Self::MapAgg(MapAgg::default()),
            (AggFunc::MultimapAgg, false) => Self::MultimapAgg(MultimapAgg::default()),
            (AggFunc::MinBy | AggFunc::MaxBy, false) => {
                Self::new_typed(expression, &DataType::Float64)
            }
            (
                function @ (AggFunc::Corr
                | AggFunc::CovarPop
                | AggFunc::CovarSamp
                | AggFunc::Skewness
                | AggFunc::Kurtosis
                | AggFunc::GeometricMean),
                false,
            ) => Self::Distribution(DistributionState::new(function)),
            (AggFunc::RegrSlope | AggFunc::RegrIntercept, false) => {
                Self::Regression(RegressionState {
                    intercept: expression.func == AggFunc::RegrIntercept,
                    ..Default::default()
                })
            }
            (AggFunc::BitwiseAnd, false) => Self::BitwiseAnd(None),
            (AggFunc::BitwiseOr, false) => Self::BitwiseOr(None),
            (AggFunc::BitwiseXor, false) => Self::BitwiseXor(None),
            (AggFunc::BoolAnd, false) => Self::BoolAnd(None),
            (AggFunc::BoolOr, false) => Self::BoolOr(None),
            (AggFunc::Avg, false) => Self::Avg { sum: 0.0, count: 0 },
            (
                function @ (AggFunc::StddevPop
                | AggFunc::StddevSamp
                | AggFunc::VariancePop
                | AggFunc::VarianceSamp),
                false,
            ) => Self::Moments {
                function,
                count: 0,
                mean: 0.0,
                m2: 0.0,
            },
            (
                function @ (AggFunc::StddevPop
                | AggFunc::StddevSamp
                | AggFunc::VariancePop
                | AggFunc::VarianceSamp),
                true,
            ) => Self::MomentsDistinct(Box::new(MomentsDistinctState {
                function,
                count: 0,
                mean: 0.0,
                m2: 0.0,
                values: DistinctSet::new(),
            })),
            (AggFunc::StringAgg, _) => Self::StringAgg {
                value: None,
                delimiter: expression.delimiter.clone().unwrap_or_default(),
                ordered_values: expression.string_agg_order_desc.map(|_| Vec::new()),
                ordered_desc: expression.string_agg_order_desc,
            },
            (AggFunc::ArrayAgg, _) => {
                let ordering = expression
                    .array_agg_order_by
                    .as_ref()
                    .into_iter()
                    .flatten()
                    .map(|(_, ascending, nulls_first)| (*ascending, *nulls_first))
                    .collect();
                Self::ArrayAgg {
                    values: Vec::new(),
                    accounted_bytes: 0,
                    ordering,
                    distinct_values: expression.distinct.then(|| Box::new(DistinctSet::new())),
                }
            }
            (AggFunc::Count, true) => Self::CountDistinct(DistinctSet::new()),
            (AggFunc::Sum, true) => Self::SumDistinct(DistinctSet::new()),
            (AggFunc::Avg, true) => Self::AvgDistinct(DistinctSet::new()),
            (AggFunc::ApproxDistinct, _) => Self::ApproxDistinct(
                expression
                    .hll_precision
                    .map(|p| {
                        if expression.sql_hll {
                            HllSketch::sql_distinct(p)
                        } else {
                            HllSketch::new(p)
                        }
                        .expect("validated sketch precision")
                    })
                    .unwrap_or_else(HllSketch::default_precision),
            ),
            (AggFunc::MergeHll, _) => Self::MergeHll(None),
            (AggFunc::ApproxSet, _) => {
                Self::TrinoHyperLogLog(kaveon_core::trino_hll::TrinoHyperLogLog::default())
            }
            (AggFunc::ApproxPercentile, _) => Self::ApproxPercentile {
                sketch: PercentileSketch::Plain(KllSketch::default_k()),
                percentiles: expression
                    .percentiles
                    .clone()
                    .expect("aggregate validation requires the percentiles"),
            },
            (AggFunc::ApproxDistinctState, _) => {
                Self::DistinctSketch(HllSketch::default_precision())
            }
            (AggFunc::ColumnStatistics, _) => {
                Self::ColumnReadProfile(Box::new(ColumnReadProfile::untyped()))
            }
            (_, true) => unreachable!("aggregate validation rejects unsupported DISTINCT"),
        }
    }

    /// Whether this state is a sketch: folded whole arrays or single rows
    /// at a time through [`Self::fold_sketch`] / [`Self::fold_sketch_row`].
    pub fn is_sketch(&self) -> bool {
        matches!(
            self,
            Self::ApproxDistinct(_)
                | Self::TrinoHyperLogLog(_)
                | Self::MergeHll(_)
                | Self::ApproxPercentile { .. }
                | Self::DistinctSketch(_)
                | Self::ColumnReadProfile(_)
        )
    }

    /// Bytes a sketch state holds, for accounting; zero for other states.
    pub fn sketch_bytes(&self) -> u64 {
        match self {
            Self::ApproxDistinct(sketch) | Self::DistinctSketch(sketch) => {
                sketch.memory_bytes() as u64
            }
            Self::TrinoHyperLogLog(sketch) => sketch.memory_bytes() as u64,
            Self::MergeHll(h) => h.as_ref().map_or(0, |h| h.memory_bytes() as u64),
            Self::ApproxPercentile { sketch, .. } => sketch.memory_bytes() as u64,
            Self::ColumnReadProfile(profile) => profile.memory_bytes() as u64,
            _ => 0,
        }
    }

    /// Fold every non-null value of `array` into the sketch (a column
    /// profile counts the nulls too).
    pub fn fold_sketch(&mut self, array: &ArrayRef) -> Result<()> {
        match self {
            Self::ApproxDistinct(sketch) | Self::DistinctSketch(sketch) => {
                kaveon_core::sketch::fold_distinct(array, sketch)
            }
            Self::MergeHll(_) => {
                let mut scratch = String::new();
                for row in 0..array.len() {
                    self.fold_sketch_row(array, row, &mut scratch)?;
                }
                Ok(())
            }
            Self::TrinoHyperLogLog(sketch) => {
                for row in 0..array.len() {
                    sketch.fold_row(array, row)?;
                }
                Ok(())
            }
            Self::ApproxPercentile { sketch, .. } => {
                if array.data_type() == &DataType::Null {
                    return Ok(());
                }
                if let Some(pair) = weighted::input(array)? {
                    for row in 0..array.len() {
                        sketch.push(pair, row)?;
                    }
                    return Ok(());
                }
                for row in 0..array.len() {
                    check_percentile_value(array, row)?;
                }
                kaveon_core::sketch::fold_quantiles(array, sketch.plain()?)
            }
            Self::ColumnReadProfile(profile) => profile.fold_array(array),
            _ => Err(exec_err(
                "sketch fold applied to a non-sketch aggregate state",
            )),
        }
    }

    /// Fold one row of `array` into the sketch; `text` is scratch kept
    /// between rows.
    pub fn fold_sketch_row(
        &mut self,
        array: &ArrayRef,
        row: usize,
        text: &mut String,
    ) -> Result<()> {
        match self {
            Self::ApproxDistinct(sketch) | Self::DistinctSketch(sketch) => {
                kaveon_core::sketch::fold_distinct_row(array, row, sketch, text)
            }
            Self::MergeHll(state) => {
                if array.is_null(row) {
                    return Ok(());
                }
                let array = array
                    .as_any()
                    .downcast_ref::<arrow::array::StringArray>()
                    .ok_or_else(|| exec_err("MERGE requires a sketch"))?;
                let bytes = kaveon_core::sketch::base64_decode(array.value(row))
                    .ok_or_else(|| exec_err("invalid sketch encoding"))?;
                let value = kaveon_core::trino_hll::TrinoHyperLogLog::from_bytes(&bytes)?;
                if let Some(sketch) = state {
                    sketch.merge(&value);
                } else {
                    *state = Some(value);
                }
                Ok(())
            }
            Self::TrinoHyperLogLog(sketch) => sketch.fold_row(array, row),
            Self::ApproxPercentile { sketch, .. } => {
                if array.data_type() == &DataType::Null {
                    return Ok(());
                }
                if let Some(pair) = weighted::input(array)? {
                    return sketch.push(pair, row);
                }
                check_percentile_value(array, row)?;
                kaveon_core::sketch::fold_quantiles_row(array, row, sketch.plain()?)
            }
            // The profile folds arrays: the row as a one-row slice (its
            // buffers shared, not copied).
            Self::ColumnReadProfile(profile) => profile.fold_array(&array.slice(row, 1)),
            _ => Err(exec_err(
                "sketch fold applied to a non-sketch aggregate state",
            )),
        }
    }

    /// The estimates an `ApproxPercentile` state answers, one per
    /// fraction; `None` when no value was folded in.
    pub fn percentile_result(&self) -> Result<Option<Vec<Option<f64>>>> {
        let Self::ApproxPercentile {
            sketch,
            percentiles,
        } = self
        else {
            return Err(exec_err(
                "percentile result requested from a non-percentile aggregate state",
            ));
        };
        if sketch.is_empty() {
            return Ok(None);
        }
        Ok(Some(sketch.quantiles(&percentiles.fractions)))
    }

    /// Fold a whole batch's worth of integers at once: `sum` over `count`
    /// non-null values, and their extremes. One enum dispatch per batch
    /// instead of one per row.
    pub fn update_integer_batch(
        &mut self,
        sum: i128,
        count: u64,
        min: Option<i64>,
        max: Option<i64>,
    ) -> Result<()> {
        match self {
            Self::IntegerSum {
                sum: total,
                count: total_count,
            } => {
                *total = total
                    .checked_add(sum)
                    .ok_or_else(|| exec_err("integer SUM overflow"))?;
                *total_count = total_count
                    .checked_add(count)
                    .ok_or_else(|| exec_err("integer SUM count overflow"))?;
            }
            Self::IntegerMin(current) => {
                if let Some(min) = min {
                    *current = Some(current.map_or(min, |old| old.min(min)));
                }
            }
            Self::IntegerMax(current) => {
                if let Some(max) = max {
                    *current = Some(current.map_or(max, |old| old.max(max)));
                }
            }
            // AVG over an integer column keeps a floating-point state; the
            // exact integer sum converts once per batch, not once per row.
            Self::Sum { .. } | Self::Avg { .. } | Self::Min(_) | Self::Max(_) => {
                return self.update_numeric_batch(
                    sum as f64,
                    count,
                    min.map(|value| value as f64),
                    max.map(|value| value as f64),
                );
            }
            _ => {
                return Err(exec_err(
                    "integer batch update applied to an incompatible aggregate state",
                ));
            }
        }
        Ok(())
    }

    /// The floating-point counterpart of `update_integer_batch`.
    pub fn update_numeric_batch(
        &mut self,
        sum: f64,
        count: u64,
        min: Option<f64>,
        max: Option<f64>,
    ) -> Result<()> {
        match self {
            Self::Sum {
                sum: total,
                count: total_count,
            }
            | Self::Avg {
                sum: total,
                count: total_count,
            } => {
                *total += sum;
                *total_count += count;
            }
            Self::Min(current) => {
                if let Some(min) = min {
                    *current = Some(current.map_or(min, |old| old.min(min)));
                }
            }
            Self::Max(current) => {
                if let Some(max) = max {
                    *current = Some(current.map_or(max, |old| old.max(max)));
                }
            }
            _ => {
                return Err(exec_err(
                    "numeric batch update applied to an incompatible aggregate state",
                ));
            }
        }
        Ok(())
    }

    pub fn update_count(&mut self) -> Result<()> {
        match self {
            Self::Count(count) => {
                *count += 1;
                Ok(())
            }
            _ => Err(exec_err(
                "count update applied to a non-count aggregate state",
            )),
        }
    }

    pub fn update_boolean(&mut self, value: bool) -> Result<()> {
        match self {
            Self::BoolAnd(current) => *current = Some(current.unwrap_or(true) && value),
            Self::BoolOr(current) => *current = Some(current.unwrap_or(false) || value),
            _ => {
                return Err(exec_err(
                    "boolean update applied to a non-boolean aggregate state",
                ));
            }
        }
        Ok(())
    }

    pub fn update_numeric(&mut self, value: f64) -> Result<()> {
        match self {
            Self::Sum { sum, count } | Self::Avg { sum, count } => {
                *sum += value;
                *count += 1;
            }
            Self::Min(current) => {
                *current = Some(current.map_or(value, |existing| existing.min(value)));
            }
            Self::Max(current) => {
                *current = Some(current.map_or(value, |existing| existing.max(value)));
            }
            Self::Moments {
                count, mean, m2, ..
            } => {
                let next_count = count
                    .checked_add(1)
                    .ok_or_else(|| exec_err("statistical aggregate count overflow"))?;
                let delta = value - *mean;
                *mean += delta / next_count as f64;
                let delta_after = value - *mean;
                *m2 += delta * delta_after;
                *count = next_count;
            }
            Self::MomentsDistinct(state) => {
                let bits = if value == 0.0 {
                    0
                } else if value.is_nan() {
                    f64::NAN.to_bits()
                } else {
                    value.to_bits()
                };
                insert_moments_distinct(state, AggregateValue::Float64Bits(bits))?;
            }
            _ => {
                return Err(exec_err(
                    "numeric update applied to an incompatible aggregate state",
                ));
            }
        }
        Ok(())
    }

    pub fn update_utf8(&mut self, value: &str) -> Result<()> {
        match self {
            Self::Utf8Min(current) => {
                if current.as_ref().is_none_or(|old| value < old.as_str()) {
                    *current = Some(value.to_owned());
                }
            }
            Self::Utf8Max(current) => {
                if current.as_ref().is_none_or(|old| value > old.as_str()) {
                    *current = Some(value.to_owned());
                }
            }
            Self::StringAgg {
                value: current,
                delimiter,
                ordered_values,
                ..
            } => {
                if let Some(values) = ordered_values {
                    if values.len() >= MAX_ORDERED_STRING_AGG_VALUES {
                        return Err(exec_err(
                            "ordered STRING_AGG exceeds the 1,000,000 values per-group limit",
                        ));
                    }
                    let total = values
                        .iter()
                        .map(String::len)
                        .try_fold(0usize, |total, len| total.checked_add(len))
                        .and_then(|total| total.checked_add(value.len()))
                        .and_then(|total| {
                            total.checked_add(values.len().saturating_mul(delimiter.len()))
                        })
                        .ok_or_else(|| exec_err("STRING_AGG state size overflow"))?;
                    if total > MAX_STRING_AGG_BYTES {
                        return Err(exec_err(format!(
                            "STRING_AGG result exceeds the {} MiB per-group limit",
                            MAX_STRING_AGG_BYTES / (1024 * 1024)
                        )));
                    }
                    values.push(value.to_owned());
                    return Ok(());
                }
                if let Some(existing) = current {
                    let required = existing
                        .len()
                        .checked_add(delimiter.len())
                        .and_then(|size| size.checked_add(value.len()))
                        .ok_or_else(|| exec_err("STRING_AGG state size overflow"))?;
                    if required > MAX_STRING_AGG_BYTES {
                        return Err(exec_err(format!(
                            "STRING_AGG result exceeds the {} MiB per-group limit",
                            MAX_STRING_AGG_BYTES / (1024 * 1024)
                        )));
                    }
                    existing.push_str(delimiter);
                    existing.push_str(value);
                } else {
                    if value.len() > MAX_STRING_AGG_BYTES {
                        return Err(exec_err(format!(
                            "STRING_AGG result exceeds the {} MiB per-group limit",
                            MAX_STRING_AGG_BYTES / (1024 * 1024)
                        )));
                    }
                    *current = Some(value.to_owned());
                }
            }
            _ => {
                return Err(exec_err(
                    "UTF-8 update applied to an incompatible aggregate state",
                ));
            }
        }
        Ok(())
    }

    pub fn update_array_agg(
        &mut self,
        value: AggregateValue,
        order_keys: Vec<AggregateValue>,
    ) -> Result<u64> {
        let growth = self.array_agg_update_growth(&value, &order_keys)?;
        if growth == 0 {
            return Ok(0);
        }
        let Self::ArrayAgg {
            values,
            accounted_bytes,
            ordering,
            distinct_values,
            ..
        } = self
        else {
            return Err(exec_err(
                "ARRAY_AGG update applied to another aggregate state",
            ));
        };
        if values.len() >= MAX_ORDERED_STRING_AGG_VALUES {
            return Err(exec_err(
                "ARRAY_AGG exceeds the 1,000,000 values per-group limit",
            ));
        }
        if ordering.len() != order_keys.len() {
            return Err(exec_err(
                "ARRAY_AGG order-key count does not match its plan",
            ));
        }
        let next_bytes = accounted_bytes
            .checked_add(growth)
            .ok_or_else(|| exec_err("ARRAY_AGG state size overflow"))?;
        if next_bytes > MAX_ARRAY_AGG_STATE_BYTES {
            return Err(exec_err(
                "ARRAY_AGG state exceeds the 16 MiB per-group limit",
            ));
        }
        values.push((order_keys, value));
        if let Some(seen) = distinct_values {
            // The state is updated only after all size checks, so the set and
            // retained pair stay in sync if an insertion fails.
            seen.insert(
                values
                    .last()
                    .expect("ARRAY_AGG value was just pushed")
                    .1
                    .clone(),
            );
        }
        *accounted_bytes = next_bytes;
        Ok(growth)
    }

    /// Returns zero when a DISTINCT input value is already retained.
    pub fn array_agg_update_growth(
        &self,
        value: &AggregateValue,
        order_keys: &[AggregateValue],
    ) -> Result<u64> {
        let Self::ArrayAgg {
            ordering,
            distinct_values,
            ..
        } = self
        else {
            return Err(exec_err(
                "ARRAY_AGG update applied to another aggregate state",
            ));
        };
        if ordering.len() != order_keys.len() {
            return Err(exec_err(
                "ARRAY_AGG order-key count does not match its plan",
            ));
        }
        if distinct_values
            .as_ref()
            .is_some_and(|values| values.contains(value))
        {
            return Ok(0);
        }
        Ok(array_agg_pair_bytes(order_keys, value).saturating_add(
            distinct_values
                .as_ref()
                .map_or(0, |_| estimated_distinct_value_bytes(value)),
        ))
    }

    pub fn array_agg_result(&self) -> Result<Option<Vec<AggregateValue>>> {
        let Self::ArrayAgg {
            values, ordering, ..
        } = self
        else {
            return Err(exec_err(
                "ARRAY_AGG result requested from another aggregate state",
            ));
        };
        if values.is_empty() {
            return Ok(None);
        }
        let mut ordered = values.clone();
        if !ordering.is_empty() {
            ordered.sort_by(|left, right| compare_array_agg_keys(&left.0, &right.0, ordering));
        }
        Ok(Some(ordered.into_iter().map(|(_, value)| value).collect()))
    }

    /// Bytes already charged for this ARRAY_AGG state, when this is one.
    pub(crate) fn array_agg_retained_bytes(&self) -> Option<u64> {
        match self {
            Self::ArrayAgg {
                accounted_bytes, ..
            } => Some(*accounted_bytes),
            _ => None,
        }
    }

    /// Validate an ARRAY_AGG partial merge and return its retained-state
    /// growth before the caller mutates the state.
    pub(crate) fn array_agg_merge_growth(&self, other: &Self) -> Result<Option<u64>> {
        let (
            Self::ArrayAgg {
                values,
                accounted_bytes,
                ordering,
                distinct_values,
            },
            Self::ArrayAgg {
                values: other_values,
                accounted_bytes: other_bytes,
                ordering: other_ordering,
                distinct_values: other_distinct_values,
            },
        ) = (self, other)
        else {
            return Ok(None);
        };
        if ordering != other_ordering {
            return Err(exec_err(
                "cannot merge ARRAY_AGG states with different ordering",
            ));
        }
        if distinct_values.is_some() != other_distinct_values.is_some() {
            return Err(exec_err(
                "cannot merge ARRAY_AGG states with different DISTINCT modes",
            ));
        }
        if let (Some(seen), Some(other_seen)) = (distinct_values, other_distinct_values) {
            let new_values = other_values
                .iter()
                .filter(|(_, value)| !seen.contains(value))
                .collect::<Vec<_>>();
            let next_count = values
                .len()
                .checked_add(new_values.len())
                .ok_or_else(|| exec_err("ARRAY_AGG state size overflow"))?;
            if next_count > MAX_ORDERED_STRING_AGG_VALUES {
                return Err(exec_err(
                    "ARRAY_AGG exceeds the 1,000,000 values per-group limit",
                ));
            }
            let next_bytes = new_values
                .iter()
                .fold(*accounted_bytes, |bytes, (keys, value)| {
                    bytes
                        .saturating_add(array_agg_pair_bytes(keys, value))
                        .saturating_add(estimated_distinct_value_bytes(value))
                });
            if next_bytes > MAX_ARRAY_AGG_STATE_BYTES {
                return Err(exec_err(
                    "ARRAY_AGG state exceeds the 16 MiB per-group limit",
                ));
            }
            // Make sure a malformed partial cannot claim a set inconsistent
            // with its retained rows.
            if other_seen.len() != other_values.len()
                || other_values
                    .iter()
                    .any(|(_, value)| !other_seen.contains(value))
            {
                return Err(exec_err("invalid ARRAY_AGG DISTINCT partial state"));
            }
            return Ok(Some(next_bytes.saturating_sub(*accounted_bytes)));
        }
        if values
            .len()
            .checked_add(other_values.len())
            .is_none_or(|count| count > MAX_ORDERED_STRING_AGG_VALUES)
        {
            return Err(exec_err(
                "ARRAY_AGG exceeds the 1,000,000 values per-group limit",
            ));
        }
        let next_bytes = accounted_bytes
            .checked_add(*other_bytes)
            .ok_or_else(|| exec_err("ARRAY_AGG state size overflow"))?;
        if next_bytes > MAX_ARRAY_AGG_STATE_BYTES {
            return Err(exec_err(
                "ARRAY_AGG state exceeds the 16 MiB per-group limit",
            ));
        }
        Ok(Some(*other_bytes))
    }

    pub fn update_distinct(&mut self, value: AggregateValue) -> Result<()> {
        self.insert_distinct(value).map(|_| ())
    }

    fn insert_distinct(&mut self, value: AggregateValue) -> Result<bool> {
        match self {
            Self::Exact {
                scale,
                distinct: Some(values),
                ..
            } => {
                match (&value, *scale) {
                    (AggregateValue::UInt64(_), None) => {}
                    (AggregateValue::Decimal128(_, actual), Some(expected))
                        if *actual == expected => {}
                    _ => return Err(exec_err("exact numeric input type mismatch")),
                }
                Ok(values.insert(value))
            }
            Self::MomentsDistinct(state) => insert_moments_distinct(state, value),
            Self::CountDistinct(values)
            | Self::SumDistinct(values)
            | Self::AvgDistinct(values)
            | Self::IntegerSumDistinct(values) => {
                if matches!(value, AggregateValue::Null) {
                    return Ok(false);
                }
                Ok(values.insert(value))
            }
            _ => Err(exec_err(
                "distinct update applied to a non-distinct aggregate state",
            )),
        }
    }

    pub fn merge(&mut self, partial: &Self) -> Result<()> {
        if let (
            Self::Exact {
                function,
                scale,
                value,
                distinct,
            },
            Self::Exact {
                function: other,
                scale: other_scale,
                value: other_value,
                distinct: other_distinct,
            },
        ) = (&mut *self, partial)
        {
            if function != other
                || scale != other_scale
                || distinct.is_some() != other_distinct.is_some()
            {
                return Err(exec_err("incompatible exact numeric partials"));
            }
            if let (Some(values), Some(other_values)) = (distinct, other_distinct) {
                validate_distinct_values(values)?;
                validate_distinct_values(other_values)?;
                values.extend(other_values.iter().cloned());
            } else if let Some(number) = other_value {
                *value = Some(match (*function, *value) {
                    (AggFunc::Sum, Some(old)) => old
                        .checked_add(*number)
                        .ok_or_else(|| exec_err("exact SUM overflow"))?,
                    (AggFunc::Min, Some(old)) => old.min(*number),
                    (AggFunc::Max, Some(old)) => old.max(*number),
                    (_, None) => *number,
                    _ => return Err(exec_err("invalid exact aggregate function")),
                });
            }
            return Ok(());
        }
        match (self, partial) {
            (
                Self::IntegerSum { sum, count },
                Self::IntegerSum {
                    sum: other,
                    count: other_count,
                },
            ) => {
                *sum = sum
                    .checked_add(*other)
                    .ok_or_else(|| exec_err("integer SUM merge overflow"))?;
                *count = count
                    .checked_add(*other_count)
                    .ok_or_else(|| exec_err("integer SUM count overflow"))?;
            }
            (Self::MapAgg(left), Self::MapAgg(right)) => left.merge(right),
            (Self::MultimapAgg(left), Self::MultimapAgg(right)) => {
                left.0.extend_from_slice(&right.0)
            }
            (Self::Interval(left), Self::Interval(right)) => left.merge(right)?,
            (Self::Number(left), Self::Number(right)) => left.merge(right)?,
            (Self::Histogram(left), Self::Histogram(right)) => left.merge(right)?,
            (Self::ApproxMostFrequent(left), Self::ApproxMostFrequent(right)) => {
                left.merge(right)?;
            }
            (Self::Keyed(left), Self::Keyed(right)) => left.merge(right)?,
            (Self::Distribution(a), Self::Distribution(b)) => a.merge(b)?,
            (Self::Regression(state), Self::Regression(other)) => state.merge(other)?,
            (Self::BitwiseAnd(value), Self::BitwiseAnd(other)) => {
                if let Some(n) = other {
                    *value = Some(value.map_or(*n, |old| old & *n));
                }
            }
            (Self::BitwiseOr(value), Self::BitwiseOr(other)) => {
                if let Some(n) = other {
                    *value = Some(value.map_or(*n, |old| old | *n));
                }
            }
            (Self::BitwiseXor(value), Self::BitwiseXor(other)) => {
                if let Some(n) = other {
                    *value = Some(value.map_or(*n, |old| old ^ *n));
                }
            }
            (Self::IntegerMin(value), Self::IntegerMin(other)) => {
                if let Some(n) = other {
                    *value = Some(value.map_or(*n, |old| old.min(*n)));
                }
            }
            (Self::IntegerMax(value), Self::IntegerMax(other)) => {
                if let Some(n) = other {
                    *value = Some(value.map_or(*n, |old| old.max(*n)));
                }
            }
            (
                Self::DecimalSum { sum, count, scale },
                Self::DecimalSum {
                    sum: other,
                    count: other_count,
                    scale: other_scale,
                },
            ) if scale == other_scale => {
                *sum = sum
                    .checked_add(*other)
                    .ok_or_else(|| exec_err("decimal SUM merge overflow"))?;
                *count = count
                    .checked_add(*other_count)
                    .ok_or_else(|| exec_err("decimal SUM count overflow"))?;
            }
            (
                Self::DecimalAvg { sum, count, scale },
                Self::DecimalAvg {
                    sum: other,
                    count: other_count,
                    scale: other_scale,
                },
            ) if scale == other_scale => {
                *sum = sum
                    .checked_add(*other)
                    .ok_or_else(|| exec_err("decimal AVG sum overflow"))?;
                *count = count
                    .checked_add(*other_count)
                    .ok_or_else(|| exec_err("decimal AVG count overflow"))?;
            }
            (
                Self::Sum { sum, count },
                Self::Sum {
                    sum: other_sum,
                    count: other_count,
                },
            )
            | (
                Self::Avg { sum, count },
                Self::Avg {
                    sum: other_sum,
                    count: other_count,
                },
            ) => {
                let merged_count = count
                    .checked_add(*other_count)
                    .ok_or_else(|| exec_err("floating aggregate count overflow"))?;
                *sum += other_sum;
                *count = merged_count;
            }
            (
                Self::Moments {
                    function,
                    count,
                    mean,
                    m2,
                },
                Self::Moments {
                    function: other_function,
                    count: other_count,
                    mean: other_mean,
                    m2: other_m2,
                },
            ) if function == other_function => {
                if *other_count > 0 {
                    if *count == 0 {
                        *count = *other_count;
                        *mean = *other_mean;
                        *m2 = *other_m2;
                    } else {
                        let merged_count = count
                            .checked_add(*other_count)
                            .ok_or_else(|| exec_err("statistical aggregate count overflow"))?;
                        let delta = *other_mean - *mean;
                        let left_weight = *count as f64;
                        let right_weight = *other_count as f64;
                        let total_weight = merged_count as f64;
                        *mean += delta * right_weight / total_weight;
                        *m2 +=
                            *other_m2 + delta * delta * left_weight * right_weight / total_weight;
                        *count = merged_count;
                    }
                }
            }
            (Self::MomentsDistinct(state), Self::MomentsDistinct(other)) => {
                merge_moments_distinct(state, other)?;
            }
            (Self::Count(count), Self::Count(other)) => {
                *count = count
                    .checked_add(*other)
                    .ok_or_else(|| exec_err("COUNT merge overflow"))?;
            }
            (Self::Min(value), Self::Min(other)) => {
                if let Some(other) = other {
                    *value = Some(value.map_or(*other, |current| current.min(*other)));
                }
            }
            (Self::Max(value), Self::Max(other)) => {
                if let Some(other) = other {
                    *value = Some(value.map_or(*other, |current| current.max(*other)));
                }
            }
            (Self::BoolAnd(value), Self::BoolAnd(other)) => {
                if let Some(other) = other {
                    *value = Some(value.unwrap_or(true) && *other);
                }
            }
            (Self::BoolOr(value), Self::BoolOr(other)) => {
                if let Some(other) = other {
                    *value = Some(value.unwrap_or(false) || *other);
                }
            }
            (Self::Utf8Min(value), Self::Utf8Min(other)) => {
                if let Some(other) = other
                    && value.as_ref().is_none_or(|current| other < current)
                {
                    *value = Some(other.clone());
                }
            }
            (Self::Utf8Max(value), Self::Utf8Max(other)) => {
                if let Some(other) = other
                    && value.as_ref().is_none_or(|current| other > current)
                {
                    *value = Some(other.clone());
                }
            }
            (
                Self::StringAgg {
                    value,
                    delimiter,
                    ordered_values,
                    ordered_desc,
                },
                Self::StringAgg {
                    value: other,
                    delimiter: other_delimiter,
                    ordered_values: other_ordered_values,
                    ordered_desc: other_ordered_desc,
                },
            ) => {
                if delimiter != other_delimiter {
                    return Err(exec_err(
                        "cannot merge STRING_AGG states with different separators",
                    ));
                }
                if ordered_desc != other_ordered_desc {
                    return Err(exec_err(
                        "cannot merge STRING_AGG states with different ordering",
                    ));
                }
                if let (Some(values), Some(other_values)) =
                    (ordered_values.as_mut(), other_ordered_values.as_ref())
                {
                    if values
                        .len()
                        .checked_add(other_values.len())
                        .is_none_or(|count| count > MAX_ORDERED_STRING_AGG_VALUES)
                    {
                        return Err(exec_err(
                            "ordered STRING_AGG exceeds the 1,000,000 values per-group limit",
                        ));
                    }
                    let total = values
                        .iter()
                        .chain(other_values.iter())
                        .map(String::len)
                        .try_fold(0usize, |total, len| total.checked_add(len))
                        .ok_or_else(|| exec_err("STRING_AGG state size overflow"))?;
                    let separators = values
                        .len()
                        .saturating_add(other_values.len())
                        .saturating_sub(1)
                        .saturating_mul(delimiter.len());
                    if total.saturating_add(separators) > MAX_STRING_AGG_BYTES {
                        return Err(exec_err(format!(
                            "STRING_AGG result exceeds the {} MiB per-group limit",
                            MAX_STRING_AGG_BYTES / (1024 * 1024)
                        )));
                    }
                    values.extend(other_values.iter().cloned());
                    return Ok(());
                }
                if let Some(other) = other {
                    if let Some(existing) = value {
                        let required = existing
                            .len()
                            .checked_add(delimiter.len())
                            .and_then(|size| size.checked_add(other.len()))
                            .ok_or_else(|| exec_err("STRING_AGG state size overflow"))?;
                        if required > MAX_STRING_AGG_BYTES {
                            return Err(exec_err(format!(
                                "STRING_AGG result exceeds the {} MiB per-group limit",
                                MAX_STRING_AGG_BYTES / (1024 * 1024)
                            )));
                        }
                        existing.push_str(delimiter);
                        existing.push_str(other);
                    } else {
                        if other.len() > MAX_STRING_AGG_BYTES {
                            return Err(exec_err(format!(
                                "STRING_AGG result exceeds the {} MiB per-group limit",
                                MAX_STRING_AGG_BYTES / (1024 * 1024)
                            )));
                        }
                        *value = Some(other.clone());
                    }
                }
            }
            (
                Self::ArrayAgg {
                    values,
                    accounted_bytes,
                    ordering,
                    distinct_values,
                },
                Self::ArrayAgg {
                    values: other,
                    accounted_bytes: other_accounted_bytes,
                    ordering: other_ordering,
                    distinct_values: other_distinct_values,
                },
            ) => {
                if ordering != other_ordering {
                    return Err(exec_err(
                        "cannot merge ARRAY_AGG states with different ordering",
                    ));
                }
                if distinct_values.is_some() != other_distinct_values.is_some() {
                    return Err(exec_err(
                        "cannot merge ARRAY_AGG states with different DISTINCT modes",
                    ));
                }
                let accepted = if let (Some(seen), Some(other_seen)) =
                    (distinct_values.as_ref(), other_distinct_values.as_ref())
                {
                    if other_seen.len() != other.len()
                        || other.iter().any(|(_, value)| !other_seen.contains(value))
                    {
                        return Err(exec_err("invalid ARRAY_AGG DISTINCT partial state"));
                    }
                    other
                        .iter()
                        .filter(|(_, value)| !seen.contains(value))
                        .cloned()
                        .collect::<Vec<_>>()
                } else {
                    other.clone()
                };
                if values.len().saturating_add(accepted.len()) > MAX_ORDERED_STRING_AGG_VALUES {
                    return Err(exec_err(
                        "ARRAY_AGG exceeds the 1,000,000 values per-group limit",
                    ));
                }
                let next_bytes = if distinct_values.is_some() {
                    accepted
                        .iter()
                        .fold(*accounted_bytes, |bytes, (keys, value)| {
                            bytes
                                .saturating_add(array_agg_pair_bytes(keys, value))
                                .saturating_add(estimated_distinct_value_bytes(value))
                        })
                } else {
                    accounted_bytes
                        .checked_add(*other_accounted_bytes)
                        .ok_or_else(|| exec_err("ARRAY_AGG state size overflow"))?
                };
                if next_bytes > MAX_ARRAY_AGG_STATE_BYTES {
                    return Err(exec_err(
                        "ARRAY_AGG state exceeds the 16 MiB per-group limit",
                    ));
                }
                if let Some(seen) = distinct_values {
                    seen.extend(accepted.iter().map(|(_, value)| value.clone()));
                }
                values.extend(accepted);
                *accounted_bytes = next_bytes;
            }
            (Self::CountDistinct(values), Self::CountDistinct(other))
            | (Self::IntegerSumDistinct(values), Self::IntegerSumDistinct(other))
            | (Self::SumDistinct(values), Self::SumDistinct(other))
            | (Self::AvgDistinct(values), Self::AvgDistinct(other)) => {
                validate_distinct_values(values)?;
                validate_distinct_values(other)?;
                values.extend(other.iter().cloned());
            }
            (Self::ApproxDistinct(sketch), Self::ApproxDistinct(other)) => {
                sketch.merge(other)?;
            }
            (Self::MergeHll(state), Self::MergeHll(other)) => {
                if let Some(value) = other {
                    state.get_or_insert_default().merge(value);
                }
            }
            (Self::TrinoHyperLogLog(sketch), Self::TrinoHyperLogLog(other)) => sketch.merge(other),
            (
                Self::ApproxPercentile {
                    sketch,
                    percentiles,
                },
                Self::ApproxPercentile {
                    sketch: other,
                    percentiles: other_percentiles,
                },
            ) => {
                if percentiles != other_percentiles {
                    return Err(exec_err(
                        "cannot merge APPROX_PERCENTILE states of different percentiles",
                    ));
                }
                sketch.merge(other)?;
            }
            (Self::DistinctSketch(sketch), Self::DistinctSketch(other)) => {
                sketch.merge(other)?;
            }
            (Self::ColumnReadProfile(profile), Self::ColumnReadProfile(other)) => {
                profile.merge(other)?;
            }
            _ => return Err(exec_err("cannot merge incompatible aggregate states")),
        }
        Ok(())
    }

    pub fn count_result(&self) -> Result<u64> {
        match self {
            Self::Count(count) => Ok(*count),
            Self::CountDistinct(values) => Ok(values.len() as u64),
            Self::ApproxDistinct(sketch) => Ok(sketch.estimate()),
            _ => Err(exec_err(
                "count result requested from a non-count aggregate state",
            )),
        }
    }

    pub fn numeric_result(&self) -> Result<Option<f64>> {
        match self {
            Self::Keyed(k) => match k.result()? {
                FinalAggregateValue::Numeric(value) => Ok(value),
                _ => Err(exec_err("keyed result type mismatch")),
            },
            Self::Distribution(state) => Ok(state.result()),
            Self::Regression(state) => Ok(state.result()),
            Self::Sum { sum, count } => Ok((*count > 0).then_some(*sum)),
            Self::Min(value) | Self::Max(value) => Ok(*value),
            Self::Avg { sum, count } => Ok((*count > 0).then(|| *sum / *count as f64)),
            Self::Moments {
                function,
                count,
                m2,
                ..
            } => statistical_result(*function, *count, *m2),
            Self::MomentsDistinct(state) => {
                statistical_result(state.function, state.count, state.m2)
            }
            Self::SumDistinct(values) => {
                if values.is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(values.iter().map(aggregate_value_to_f64).sum::<f64>()))
                }
            }
            Self::AvgDistinct(values) => {
                if values.is_empty() {
                    Ok(None)
                } else {
                    let sum: f64 = values.iter().map(aggregate_value_to_f64).sum();
                    Ok(Some(sum / values.len() as f64))
                }
            }
            Self::ApproxPercentile {
                percentiles: Percentiles { list: false, .. },
                ..
            } => Ok(self.percentile_result()?.and_then(|values| values[0])),
            _ => Err(exec_err(
                "numeric result requested from a count aggregate state",
            )),
        }
    }

    pub fn boolean_result(&self) -> Result<Option<bool>> {
        match self {
            Self::Keyed(k) => match k.result()? {
                FinalAggregateValue::Boolean(value) => Ok(value),
                _ => Err(exec_err("keyed result type mismatch")),
            },
            Self::BoolAnd(value) | Self::BoolOr(value) => Ok(*value),
            _ => Err(exec_err(
                "boolean result requested from a non-boolean aggregate state",
            )),
        }
    }

    /// The text result: a MIN/MAX over text, a distinct sketch's compact
    /// bytes in base64, a column profile's JSON.
    pub fn utf8_result(&self) -> Result<Option<String>> {
        match self {
            Self::Keyed(k) => match k.result()? {
                FinalAggregateValue::Utf8(value) => Ok(value),
                _ => Err(exec_err("keyed result type mismatch")),
            },
            Self::Utf8Min(value) | Self::Utf8Max(value) => Ok(value.clone()),
            Self::StringAgg {
                value: _value,
                delimiter,
                ordered_values: Some(values),
                ordered_desc,
            } => {
                if values.is_empty() {
                    return Ok(None);
                }
                let mut values = values.clone();
                values.sort_unstable();
                if ordered_desc == &Some(true) {
                    values.reverse();
                }
                Ok(Some(values.join(delimiter)))
            }
            Self::StringAgg {
                value,
                ordered_values: None,
                ..
            } => Ok(value.clone()),
            Self::DistinctSketch(sketch) => {
                Ok(Some(kaveon_core::sketch::base64_encode(&sketch.to_bytes())))
            }
            Self::MergeHll(h) => Ok(h
                .as_ref()
                .map(|v| kaveon_core::sketch::base64_encode(&v.serialize()))),
            Self::TrinoHyperLogLog(sketch) if sketch.is_empty() => Ok(None),
            Self::TrinoHyperLogLog(sketch) => Ok(Some(kaveon_core::sketch::base64_encode(
                &sketch.serialize(),
            ))),
            Self::ColumnReadProfile(profile) => Ok(Some(
                String::from_utf8(profile.to_json_bytes()?)
                    .map_err(|_| exec_err("column profile JSON is not UTF-8"))?,
            )),
            _ => Err(exec_err(
                "UTF-8 result requested from a non-UTF-8 aggregate state",
            )),
        }
    }
}

pub fn encode_grouped_aggregate_states(groups: &[GroupedAggregateState]) -> Result<Vec<u8>> {
    let batch = grouped_aggregate_states_to_batch(groups)?;
    let schema = batch.schema();
    let mut bytes = Vec::new();
    {
        let mut writer = StreamWriter::try_new(&mut bytes, &schema)?;
        writer.write(&batch)?;
        writer.finish()?;
    }
    Ok(bytes)
}

/// Builds the canonical Arrow batch exchanged between partial and final aggregates.
pub fn grouped_aggregate_states_to_batch(groups: &[GroupedAggregateState]) -> Result<RecordBatch> {
    let count = groups.first().map_or(0, |g| g.group_keys.len());
    let types = (0..count)
        .map(|i| {
            groups
                .iter()
                .filter_map(|g| g.group_keys.get(i))
                .find_map(|value| match value {
                    AggregateValue::Null => None,
                    AggregateValue::Bool(_) => Some(DataType::Boolean),
                    AggregateValue::Int32(_) => Some(DataType::Int32),
                    AggregateValue::Int64(_) => Some(DataType::Int64),
                    AggregateValue::Float64Bits(_) => Some(DataType::Float64),
                    AggregateValue::Binary(_) => Some(DataType::Binary),
                    AggregateValue::Utf8(_) => Some(DataType::Utf8),
                    AggregateValue::UInt64(_) => Some(DataType::UInt64),
                    AggregateValue::Decimal128(_, scale) => Some(DataType::Decimal128(38, *scale)),
                })
                .unwrap_or(DataType::Null)
        })
        .collect::<Vec<_>>();
    grouped_aggregate_states_to_typed_batch(groups, &types)
}

/// Explicit key types are mandatory on the execution path: no values exist from
/// which to infer a type when a partition is empty or every group key is NULL.
pub fn grouped_aggregate_states_to_typed_batch(
    groups: &[GroupedAggregateState],
    group_types: &[DataType],
) -> Result<RecordBatch> {
    validate_group_layouts(groups)?;
    validate_group_key_types(groups, group_types)?;
    // Every key encodes into one buffer and the two binary columns are built
    // straight from it. The groups come from a map and are distinct by
    // construction; the consumers merge by hash, so no order is imposed —
    // sorting three million encoded keys cost more than producing them.
    let mut key_bytes = Vec::with_capacity(groups.len() * 24);
    let mut key_offsets = Vec::with_capacity(groups.len() + 1);
    key_offsets.push(0usize);
    for (index, group) in groups.iter().enumerate() {
        if index % 1024 == 0 {
            crate::expr_eval::check_expression_cancelled()?;
        }
        encode_group_keys_into(&group.group_keys, &mut key_bytes)?;
        key_offsets.push(key_bytes.len());
    }
    let key_of = |index: usize| &key_bytes[key_offsets[index]..key_offsets[index + 1]];
    let order = 0..groups.len();
    let mut key_values = BinaryBuilder::with_capacity(groups.len(), key_bytes.len());
    let mut state_values = BinaryBuilder::with_capacity(groups.len(), groups.len() * 24);
    let mut state_scratch = Vec::new();
    for (position, index) in order.into_iter().enumerate() {
        if position % 1024 == 0 {
            crate::expr_eval::check_expression_cancelled()?;
        }
        key_values.append_value(key_of(index));
        state_scratch.clear();
        compact_state::encode_into(&groups[index].states, &mut state_scratch)?;
        state_values.append_value(&state_scratch);
    }
    grouped_state_batch(key_values, state_values, group_types)
}

/// Encode `groups` the way the typed batch does, each into the sink
/// `partition_of` names for its encoded key bytes.
pub(crate) fn encode_groups_partitioned(
    groups: &[GroupedAggregateState],
    partition_of: &dyn Fn(&[u8]) -> usize,
    sinks: &mut [(BinaryBuilder, BinaryBuilder)],
) -> Result<()> {
    let mut key_scratch = Vec::new();
    let mut state_scratch = Vec::new();
    for (index, group) in groups.iter().enumerate() {
        if index % 1024 == 0 {
            crate::expr_eval::check_expression_cancelled()?;
        }
        key_scratch.clear();
        encode_group_keys_into(&group.group_keys, &mut key_scratch)?;
        state_scratch.clear();
        compact_state::encode_into(&group.states, &mut state_scratch)?;
        let (key_values, state_values) = &mut sinks[partition_of(&key_scratch)];
        key_values.append_value(&key_scratch);
        state_values.append_value(&state_scratch);
    }
    Ok(())
}

/// The grouped-state batch from its two encoded columns, the group key
/// types carried as schema metadata.
fn grouped_state_batch(
    mut key_values: BinaryBuilder,
    mut state_values: BinaryBuilder,
    group_types: &[DataType],
) -> Result<RecordBatch> {
    let mut schema = grouped_state_schema().as_ref().clone();
    let type_schema = Schema::new(
        group_types
            .iter()
            .enumerate()
            .map(|(i, t)| Field::new(i.to_string(), t.clone(), true))
            .collect::<Vec<_>>(),
    );
    let mut type_bytes = Vec::new();
    {
        let mut writer = StreamWriter::try_new(&mut type_bytes, &type_schema)?;
        writer.finish()?;
    }
    let names = type_bytes
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let fields = vec![
        schema
            .field(0)
            .clone()
            .with_metadata(HashMap::from([(GROUPED_KEY_TYPES.into(), names)])),
        schema.field(1).clone(),
    ];
    schema = Schema::new_with_metadata(fields, schema.metadata().clone());
    let schema = Arc::new(schema);
    Ok(RecordBatch::try_new(
        schema.clone(),
        vec![
            Arc::new(key_values.finish()),
            Arc::new(state_values.finish()),
        ],
    )?)
}

/// The partial stage's batch straight from columnar groups: keys and
/// states encoded from the columns, no row representation in between.
pub fn columnar_partial_batch(
    groups: &ColumnarGroups,
    group_types: &[DataType],
    output_types: &[DataType],
) -> Result<RecordBatch> {
    if groups.key_count() != group_types.len() {
        return Err(exec_err("aggregate key count does not match typed schema"));
    }
    for (actual, expected) in groups.logical_key_types().iter().zip(group_types) {
        if actual != logical_data_type(expected) {
            return Err(exec_err("aggregate key type does not match typed schema"));
        }
    }
    validate_state_output_types(groups.template(), output_types)?;
    let (key_values, state_values) = groups.encode()?;
    let batch = grouped_state_batch(key_values, state_values, group_types)?;
    attach_output_types(batch, output_types)
}

pub fn grouped_aggregate_key_types(schema: &SchemaRef) -> Result<Vec<DataType>> {
    validate_grouped_state_schema(schema)?;
    let types = schema
        .field(0)
        .metadata()
        .get(GROUPED_KEY_TYPES)
        .ok_or_else(|| exec_err("aggregate partial is missing group key types"))?;
    if !types.is_ascii() || types.len() % 2 != 0 {
        return Err(exec_err("invalid aggregate key type metadata"));
    }
    let bytes = (0..types.len())
        .step_by(2)
        .map(|i| {
            u8::from_str_radix(&types[i..i + 2], 16)
                .map_err(|_| exec_err("invalid aggregate key type metadata"))
        })
        .collect::<Result<Vec<_>>>()?;
    let reader = StreamReader::try_new(Cursor::new(bytes), None)?;
    Ok(reader
        .schema()
        .fields()
        .iter()
        .map(|f| f.data_type().clone())
        .collect())
}

pub fn grouped_aggregate_states_to_schema_batch(
    groups: &[GroupedAggregateState],
    group_types: &[DataType],
    output_types: &[DataType],
) -> Result<RecordBatch> {
    for group in groups {
        validate_state_output_types(&group.states, output_types)?;
    }
    let batch = grouped_aggregate_states_to_typed_batch(groups, group_types)?;
    attach_output_types(batch, output_types)
}

/// Every state must finish into its declared output type.
fn validate_state_output_types(states: &[AggregateState], output_types: &[DataType]) -> Result<()> {
    {
        if states.len() != output_types.len() {
            return Err(exec_err("aggregate output type count mismatch"));
        }
        for (state, data_type) in states.iter().zip(output_types) {
            let expected = match state {
                AggregateState::Exact { scale: None, .. } => DataType::UInt64,
                AggregateState::Exact {
                    scale: Some(scale), ..
                } if matches!(data_type, DataType::Decimal128(_, actual) if actual == scale) => {
                    data_type.clone()
                }
                // Older workers advertise unsigned COUNT output on partial states.
                AggregateState::Count(_) | AggregateState::CountDistinct(_)
                    if data_type == &DataType::UInt64 =>
                {
                    DataType::UInt64
                }
                AggregateState::Count(_) | AggregateState::CountDistinct(_) => DataType::Int64,
                // UInt64 is accepted only for partial batches emitted by
                // older workers; current plans advertise BIGINT.
                AggregateState::ApproxDistinct(_) if data_type == &DataType::UInt64 => {
                    DataType::UInt64
                }
                AggregateState::ApproxDistinct(_) => DataType::Int64,
                AggregateState::BoolAnd(_) | AggregateState::BoolOr(_) => DataType::Boolean,
                AggregateState::ApproxPercentile { percentiles, .. } => {
                    let item = match data_type {
                        DataType::List(f) => f.data_type(),
                        other => other,
                    };
                    if !matches!(
                        item,
                        DataType::Float32 | DataType::Float64 | DataType::Int64
                    ) {
                        return Err(exec_err("invalid percentile state output type"));
                    }
                    percentile_output_type(item, percentiles.list)
                }
                AggregateState::ArrayAgg { .. } if matches!(data_type, DataType::List(_)) => {
                    data_type.clone()
                }
                AggregateState::DistinctSketch(_)
                | AggregateState::TrinoHyperLogLog(_)
                | AggregateState::MergeHll(_)
                | AggregateState::ColumnReadProfile(_) => DataType::Utf8,
                AggregateState::DecimalSum { scale, .. } => DataType::Decimal128(38, *scale),
                AggregateState::DecimalAvg { scale, .. } if matches!(data_type, DataType::Decimal128(_, actual) if actual == scale) => {
                    data_type.clone()
                }
                AggregateState::BitwiseAnd(_) => DataType::Int64,
                AggregateState::BitwiseOr(_) => DataType::Int64,
                AggregateState::BitwiseXor(_) => DataType::Int64,
                AggregateState::IntegerSum { .. } | AggregateState::IntegerSumDistinct(_) => {
                    DataType::Int64
                }
                AggregateState::IntegerMin(_) | AggregateState::IntegerMax(_)
                    if matches!(
                        data_type,
                        DataType::Int32
                            | DataType::Int64
                            | DataType::Date32
                            | DataType::Timestamp(_, _)
                    ) =>
                {
                    data_type.clone()
                }
                AggregateState::Utf8Min(_) | AggregateState::Utf8Max(_)
                    if matches!(data_type, DataType::Utf8 | DataType::LargeUtf8) =>
                {
                    data_type.clone()
                }
                AggregateState::Number(_) if is_number(data_type) => data_type.clone(),
                AggregateState::Interval(total) if total.data_type() == *data_type => {
                    data_type.clone()
                }
                AggregateState::MultimapAgg(_) if matches!(data_type, DataType::List(item) if is_histogram_pair(item.data_type())) => {
                    data_type.clone()
                }
                AggregateState::MapAgg(_)
                | AggregateState::MultimapAgg(_)
                | AggregateState::Histogram(_)
                | AggregateState::ApproxMostFrequent(_)
                    if matches!(data_type, DataType::Map(_, false)) =>
                {
                    data_type.clone()
                }
                AggregateState::Keyed(state) if state.kind == KeyedExtreme::kind(data_type) => {
                    data_type.clone()
                }
                AggregateState::Distribution(
                    DistributionState::Paired { .. } | DistributionState::LogMean { .. },
                )
                | AggregateState::Regression(_)
                | AggregateState::Sum { .. }
                | AggregateState::Avg { .. }
                | AggregateState::Min(_)
                | AggregateState::Max(_)
                    if data_type == &DataType::Float32 =>
                {
                    DataType::Float32
                }
                AggregateState::StringAgg { .. }
                    if matches!(data_type, DataType::Utf8 | DataType::LargeUtf8) =>
                {
                    DataType::Utf8
                }
                _ => DataType::Float64,
            };
            if &expected != data_type {
                return Err(exec_err("aggregate state/output type mismatch"));
            }
        }
    }
    Ok(())
}

/// Carries the aggregate output types on the state column's metadata.
fn attach_output_types(batch: RecordBatch, output_types: &[DataType]) -> Result<RecordBatch> {
    let mut bytes = Vec::new();
    let schema = Schema::new(
        output_types
            .iter()
            .enumerate()
            .map(|(i, t)| Field::new(i.to_string(), t.clone(), true))
            .collect::<Vec<_>>(),
    );
    {
        let mut writer = StreamWriter::try_new(&mut bytes, &schema)?;
        writer.finish()?;
    }
    let types = bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let old = batch.schema();
    let schema = Arc::new(Schema::new_with_metadata(
        vec![
            old.field(0).clone(),
            old.field(1)
                .clone()
                .with_metadata(HashMap::from([(GROUPED_OUTPUT_TYPES.into(), types)])),
        ],
        old.metadata().clone(),
    ));
    Ok(RecordBatch::try_new(schema, batch.columns().to_vec())?)
}

pub fn grouped_aggregate_output_types(schema: &SchemaRef) -> Result<Vec<DataType>> {
    validate_grouped_state_schema(schema)?;
    let Some(types) = schema.field(1).metadata().get(GROUPED_OUTPUT_TYPES) else {
        return Ok(vec![]);
    };
    if !types.is_ascii() || types.len() % 2 != 0 {
        return Err(exec_err("invalid aggregate output type metadata"));
    }
    let bytes = (0..types.len())
        .step_by(2)
        .map(|i| {
            u8::from_str_radix(&types[i..i + 2], 16)
                .map_err(|_| exec_err("invalid aggregate output type metadata"))
        })
        .collect::<Result<Vec<_>>>()?;
    let reader = StreamReader::try_new(Cursor::new(bytes), None)?;
    Ok(reader
        .schema()
        .fields()
        .iter()
        .map(|f| f.data_type().clone())
        .collect())
}

pub(crate) fn validate_group_key_types(
    groups: &[GroupedAggregateState],
    types: &[DataType],
) -> Result<()> {
    for group in groups {
        if group.group_keys.len() != types.len() {
            return Err(exec_err("aggregate key count does not match typed schema"));
        }
        for (key, data_type) in group.group_keys.iter().zip(types) {
            // A dictionary-encoded key carries its value type across the exchange.
            let data_type = logical_data_type(data_type);
            let decimal_matches = matches!((key, data_type), (AggregateValue::Decimal128(_, scale), DataType::Decimal128(_, expected)) if scale == expected);
            if !decimal_matches
                && !matches!(
                    (key, data_type),
                    (AggregateValue::Null, _)
                        | (AggregateValue::Bool(_), DataType::Boolean)
                        | (AggregateValue::Int32(_), DataType::Int32 | DataType::Date32)
                        | (
                            AggregateValue::Int64(_),
                            DataType::Int64 | DataType::Date64 | DataType::Timestamp(_, _)
                        )
                        | (AggregateValue::UInt64(_), DataType::UInt64)
                        | (AggregateValue::Float64Bits(_), DataType::Float64)
                        | (AggregateValue::Binary(_), DataType::Binary)
                        | (
                            AggregateValue::Utf8(_),
                            DataType::Utf8 | DataType::LargeUtf8
                        )
                )
            {
                return Err(exec_err("aggregate key value does not match typed schema"));
            }
        }
    }
    Ok(())
}

/// Decodes canonical partial-aggregate Arrow batches received through an exchange.
/// One row's accumulators from their compact encoding, into a reused vector.
pub(crate) fn decode_group_states_into(
    bytes: &[u8],
    states: &mut Vec<AggregateState>,
) -> Result<()> {
    compact_state::decode_into(bytes, states)
}

pub fn grouped_aggregate_states_from_batches(
    batches: &[RecordBatch],
) -> Result<Vec<GroupedAggregateState>> {
    let mut groups = Vec::new();
    let mut expected_types = None;
    let mut expected_output_types = None;
    for batch in batches {
        validate_grouped_state_schema(&batch.schema())?;
        let types = grouped_aggregate_key_types(&batch.schema())?;
        let output_types = grouped_aggregate_output_types(&batch.schema())?;
        if expected_types
            .as_ref()
            .is_some_and(|expected| expected != &types)
        {
            return Err(exec_err("aggregate partial group key types differ"));
        }
        if !output_types.is_empty() {
            if expected_output_types
                .as_ref()
                .is_some_and(|expected| expected != &output_types)
            {
                return Err(exec_err("aggregate partial output types differ"));
            }
            expected_output_types = Some(output_types.clone());
        }
        expected_types = Some(types.clone());
        let keys = batch.column(0).as_binary::<i32>();
        let states = batch.column(1).as_binary::<i32>();
        for row in 0..batch.num_rows() {
            if row % 1024 == 0 {
                crate::expr_eval::check_expression_cancelled()?;
            }
            if keys.is_null(row) || states.is_null(row) {
                return Err(exec_err("grouped aggregate state row cannot contain nulls"));
            }
            let decoded_states = compact_state::decode(states.value(row))?;
            if !output_types.is_empty() {
                validate_state_output_types(&decoded_states, &output_types)?;
            }
            groups.push(GroupedAggregateState {
                group_keys: decode_group_keys(keys.value(row))?,
                states: decoded_states,
            });
            validate_group_key_types(&groups[groups.len() - 1..], &types)?;
        }
    }
    Ok(groups)
}

pub fn decode_grouped_aggregate_states(bytes: &[u8]) -> Result<Vec<GroupedAggregateState>> {
    let reader = StreamReader::try_new(Cursor::new(bytes), None)?;
    validate_grouped_state_schema(&reader.schema())?;
    let types = grouped_aggregate_key_types(&reader.schema())?;
    let output_types = grouped_aggregate_output_types(&reader.schema())?;
    let mut groups = Vec::new();
    // Keys arrive in the producer's map order; each must still be unique.
    let mut seen_keys = HashSet::<Vec<u8>>::new();
    for batch in reader {
        let batch = batch?;
        validate_grouped_state_schema(&batch.schema())?;
        let keys = batch.column(0).as_binary::<i32>();
        let states = batch.column(1).as_binary::<i32>();
        for row in 0..batch.num_rows() {
            if row % 1024 == 0 {
                crate::expr_eval::check_expression_cancelled()?;
            }
            if keys.is_null(row) || states.is_null(row) {
                return Err(exec_err("grouped aggregate state row cannot contain nulls"));
            }
            let encoded_key = keys.value(row);
            if !seen_keys.insert(encoded_key.to_vec()) {
                return Err(exec_err("grouped aggregate state contains duplicate keys"));
            }
            let decoded_states = compact_state::decode(states.value(row))?;
            if !output_types.is_empty() {
                validate_state_output_types(&decoded_states, &output_types)?;
            }
            groups.push(GroupedAggregateState {
                group_keys: decode_group_keys(encoded_key)?,
                states: decoded_states,
            });
            validate_group_key_types(&groups[groups.len() - 1..], &types)?;
        }
    }
    Ok(groups)
}

pub fn merge_grouped_aggregate_states(
    partials: impl IntoIterator<Item = GroupedAggregateState>,
) -> Result<Vec<GroupedAggregateState>> {
    let mut merged = HashMap::<Vec<AggregateValue>, Vec<AggregateState>>::new();
    let mut expected_layout = None;
    for (index, partial) in partials.into_iter().enumerate() {
        if index % 1024 == 0 {
            crate::expr_eval::check_expression_cancelled()?;
        }
        let layout = state_layout(&partial.states)?;
        match &expected_layout {
            Some(expected) if expected != &layout => {
                return Err(exec_err(
                    "grouped aggregate partials contain incompatible state layouts",
                ));
            }
            None => expected_layout = Some(layout),
            _ => {}
        }
        if let Some(states) = merged.get_mut(&partial.group_keys) {
            for (state, other) in states.iter_mut().zip(&partial.states) {
                state.merge(other)?;
            }
        } else {
            merged.insert(partial.group_keys, partial.states);
        }
    }
    let mut groups = merged
        .into_iter()
        .map(|(group_keys, states)| {
            let encoded_key = encode_group_keys(&group_keys)?;
            Ok((encoded_key, GroupedAggregateState { group_keys, states }))
        })
        .collect::<Result<Vec<_>>>()?;
    groups.sort_unstable_by(|left, right| left.0.cmp(&right.0));
    Ok(groups.into_iter().map(|(_, group)| group).collect())
}

pub(crate) fn validate_group_layouts(groups: &[GroupedAggregateState]) -> Result<()> {
    let mut expected = None;
    for group in groups {
        let layout = state_layout(&group.states)?;
        match &expected {
            Some(expected) if expected != &layout => {
                return Err(exec_err(
                    "grouped aggregate states contain incompatible state layouts",
                ));
            }
            None => expected = Some(layout),
            _ => {}
        }
    }
    Ok(())
}

fn aggregate_value_to_f64(v: &AggregateValue) -> f64 {
    match v {
        AggregateValue::Int32(n) => *n as f64,
        AggregateValue::Int64(n) => *n as f64,
        AggregateValue::UInt64(n) => *n as f64,
        AggregateValue::Decimal128(n, scale) => *n as f64 / 10f64.powi(*scale as i32),
        AggregateValue::Float64Bits(b) => f64::from_bits(*b),
        _ => 0.0,
    }
}

fn distinct_numeric_value(value: &AggregateValue) -> Result<f64> {
    match value {
        AggregateValue::Int32(_)
        | AggregateValue::Int64(_)
        | AggregateValue::UInt64(_)
        | AggregateValue::Decimal128(_, _)
        | AggregateValue::Float64Bits(_) => Ok(aggregate_value_to_f64(value)),
        _ => Err(exec_err(
            "statistical DISTINCT aggregate requires a numeric input",
        )),
    }
}

fn validate_moment_distinct_values(values: &DistinctSet, count: u64) -> Result<()> {
    validate_distinct_values(values)?;
    if values.len() as u64 != count {
        return Err(exec_err(
            "statistical DISTINCT count does not match its retained values",
        ));
    }
    for value in values {
        distinct_numeric_value(value)?;
    }
    Ok(())
}

fn update_welford(count: &mut u64, mean: &mut f64, m2: &mut f64, value: f64, next: u64) {
    let delta = value - *mean;
    *mean += delta / next as f64;
    let delta_after = value - *mean;
    *m2 += delta * delta_after;
    *count = next;
}

fn insert_moments_distinct(
    state: &mut MomentsDistinctState,
    value: AggregateValue,
) -> Result<bool> {
    if matches!(value, AggregateValue::Null) {
        return Ok(false);
    }
    let number = distinct_numeric_value(&value)?;
    if state.values.contains(&value) {
        return Ok(false);
    }
    let next_count = state
        .count
        .checked_add(1)
        .ok_or_else(|| exec_err("statistical aggregate count overflow"))?;
    state.values.insert(value);
    update_welford(
        &mut state.count,
        &mut state.mean,
        &mut state.m2,
        number,
        next_count,
    );
    Ok(true)
}

fn merge_moments_distinct(
    state: &mut MomentsDistinctState,
    other: &MomentsDistinctState,
) -> Result<()> {
    if state.function != other.function {
        return Err(exec_err("incompatible statistical aggregate functions"));
    }
    validate_moment_distinct_values(&state.values, state.count)?;
    validate_moment_distinct_values(&other.values, other.count)?;
    for value in &other.values {
        if state.values.contains(value) {
            continue;
        }
        let number = distinct_numeric_value(value)?;
        let next_count = state
            .count
            .checked_add(1)
            .ok_or_else(|| exec_err("statistical aggregate count overflow"))?;
        state.values.insert(value.clone());
        update_welford(
            &mut state.count,
            &mut state.mean,
            &mut state.m2,
            number,
            next_count,
        );
    }
    Ok(())
}

fn statistical_result(function: AggFunc, count: u64, m2: f64) -> Result<Option<f64>> {
    let denominator = match function {
        AggFunc::StddevPop | AggFunc::VariancePop => count,
        AggFunc::StddevSamp | AggFunc::VarianceSamp if count > 1 => count - 1,
        AggFunc::StddevSamp | AggFunc::VarianceSamp => return Ok(None),
        _ => return Err(exec_err("invalid statistical aggregate function")),
    };
    if count == 0 {
        Ok(None)
    } else {
        let variance = (m2 / denominator as f64).max(0.0);
        Ok(Some(
            if matches!(function, AggFunc::StddevPop | AggFunc::StddevSamp) {
                variance.sqrt()
            } else {
                variance
            },
        ))
    }
}

const STATE_SUM_DISTINCT: u8 = 7;
const STATE_AVG_DISTINCT: u8 = 8;
const STATE_BITWISE_AND_AGG: u8 = 32;
const STATE_BITWISE_OR_AGG: u8 = 33;
const STATE_BITWISE_XOR_AGG: u8 = 34;
/// Partial histograms retain one counter per distinct non-null key.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Histogram(AHashMap<AggregateValue, i64>);
impl Histogram {
    fn add(
        &mut self,
        key: AggregateValue,
        count: i64,
        memory: Option<&OperatorMemoryAccount>,
        reservations: &mut ReservationSlab,
    ) -> Result<()> {
        if key == AggregateValue::Null {
            return Ok(());
        }
        if let Some(current) = self.0.get_mut(&key) {
            *current = current
                .checked_add(count)
                .ok_or_else(|| exec_err("histogram count overflow"))?;
        } else {
            if let Some(account) = memory {
                reservations.reserve(account, estimated_distinct_value_bytes(&key) + 8)?;
            }
            self.0.insert(key, count);
        }
        Ok(())
    }
    fn merge(&mut self, other: &Self) -> Result<()> {
        let mut unused = ReservationSlab::default();
        for (key, count) in &other.0 {
            self.add(key.clone(), *count, None, &mut unused)?;
        }
        Ok(())
    }
    fn pairs(&self) -> Vec<(AggregateValue, i64)> {
        let mut pairs: Vec<_> = self.0.iter().map(|(k, n)| (k.clone(), *n)).collect();
        pairs.sort_unstable_by(|a, b| compare_array_agg_scalar(&a.0, &b.0, true, false));
        pairs
    }
    fn encode(&self) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        for (key, n) in self.pairs() {
            let payload = encode_aggregate_value(&key)?;
            write_u64(&mut bytes, payload.len())?;
            bytes.extend_from_slice(&payload);
            bytes.extend_from_slice(&n.to_le_bytes());
        }
        Ok(bytes)
    }
    fn decode(mut bytes: &[u8]) -> Result<Self> {
        let mut state = Self::default();
        while !bytes.is_empty() {
            let (len, tail) = bytes
                .split_first_chunk::<8>()
                .ok_or_else(|| exec_err("truncated histogram"))?;
            let size = usize::try_from(u64::from_le_bytes(*len))
                .map_err(|_| exec_err("histogram key overflow"))?;
            let (raw, rest) = tail
                .split_at_checked(size)
                .ok_or_else(|| exec_err("truncated histogram key"))?;
            let key = decode_aggregate_value(raw)?;
            let (n, tail) = rest
                .split_first_chunk::<8>()
                .ok_or_else(|| exec_err("truncated histogram count"))?;
            let n = i64::from_le_bytes(*n);
            if n <= 0 || key == AggregateValue::Null || state.0.insert(key, n).is_some() {
                return Err(exec_err("invalid histogram entry"));
            }
            bytes = tail;
        }
        Ok(state)
    }
}

/// Bounded Space-Saving counters for `APPROX_MOST_FREQUENT`. Partial states
/// carry the same capacity and merge by offering each worker's top counters.
#[derive(Clone, Debug, PartialEq)]
pub struct ApproxMostFrequent {
    config: kaveon_core::ApproxMostFrequentConfig,
    counters: AHashMap<AggregateValue, i64>,
}

impl ApproxMostFrequent {
    fn new(config: kaveon_core::ApproxMostFrequentConfig) -> Self {
        Self {
            config,
            counters: AHashMap::new(),
        }
    }

    fn offer(
        &mut self,
        key: AggregateValue,
        increment: i64,
        memory: Option<&OperatorMemoryAccount>,
        reservations: &mut ReservationSlab,
    ) -> Result<()> {
        if key == AggregateValue::Null {
            return Ok(());
        }
        if increment <= 0 {
            return Err(exec_err("approx_most_frequent increment must be positive"));
        }
        if let Some(count) = self.counters.get_mut(&key) {
            *count = count
                .checked_add(increment)
                .ok_or_else(|| exec_err("approx_most_frequent count overflow"))?;
            return Ok(());
        }

        let capacity = self.config.capacity as usize;
        if self.counters.len() < capacity {
            if let Some(account) = memory {
                reservations.reserve(account, estimated_distinct_value_bytes(&key) + 16)?;
            }
            self.counters.insert(key, increment);
            return Ok(());
        }

        let Some((evicted, minimum)) = self
            .counters
            .iter()
            .min_by(|(left_key, left_count), (right_key, right_count)| {
                left_count
                    .cmp(right_count)
                    .then_with(|| compare_array_agg_scalar(left_key, right_key, true, false))
            })
            .map(|(key, count)| (key.clone(), *count))
        else {
            return Err(exec_err("approx_most_frequent capacity invariant violated"));
        };
        let estimate = minimum
            .checked_add(increment)
            .ok_or_else(|| exec_err("approx_most_frequent count overflow"))?;
        if let Some(account) = memory {
            let old_bytes = estimated_distinct_value_bytes(&evicted);
            let new_bytes = estimated_distinct_value_bytes(&key);
            if new_bytes > old_bytes {
                reservations.reserve(account, new_bytes - old_bytes)?;
            }
        }
        self.counters.remove(&evicted);
        self.counters.insert(key, estimate);
        Ok(())
    }

    fn merge(&mut self, other: &Self) -> Result<()> {
        if self.config != other.config {
            return Err(exec_err(
                "approx_most_frequent partial states have different parameters",
            ));
        }
        let mut entries = other.top(self.config.capacity);
        let mut unused = ReservationSlab::default();
        for (key, count) in entries.drain(..) {
            self.offer(key, count, None, &mut unused)?;
        }
        Ok(())
    }

    fn top(&self, limit: u32) -> Vec<(AggregateValue, i64)> {
        let mut entries = self
            .counters
            .iter()
            .map(|(key, count)| (key.clone(), *count))
            .collect::<Vec<_>>();
        entries.sort_by(|(left_key, left_count), (right_key, right_count)| {
            right_count
                .cmp(left_count)
                .then_with(|| compare_array_agg_scalar(left_key, right_key, true, false))
        });
        entries.truncate(limit as usize);
        entries
    }

    fn pairs(&self) -> Vec<(AggregateValue, AggregateValue)> {
        self.top(self.config.buckets)
            .into_iter()
            .map(|(key, count)| (key, AggregateValue::Int64(count)))
            .collect()
    }

    fn encode(&self) -> Result<Vec<u8>> {
        let mut bytes = vec![1];
        bytes.extend_from_slice(&self.config.buckets.to_le_bytes());
        bytes.extend_from_slice(&self.config.capacity.to_le_bytes());
        let entries = self.top(self.config.capacity);
        write_u64(&mut bytes, entries.len())?;
        for (key, count) in entries {
            let payload = encode_aggregate_value(&key)?;
            write_u64(&mut bytes, payload.len())?;
            bytes.extend_from_slice(&payload);
            bytes.extend_from_slice(&count.to_le_bytes());
        }
        Ok(bytes)
    }

    fn decode(mut bytes: &[u8]) -> Result<Self> {
        let (version, rest) = bytes
            .split_first()
            .ok_or_else(|| exec_err("truncated approx_most_frequent state"))?;
        if *version != 1 {
            return Err(exec_err("unsupported approx_most_frequent state version"));
        }
        bytes = rest;
        let (buckets, rest) = bytes
            .split_first_chunk::<4>()
            .ok_or_else(|| exec_err("truncated approx_most_frequent buckets"))?;
        let (capacity, rest) = rest
            .split_first_chunk::<4>()
            .ok_or_else(|| exec_err("truncated approx_most_frequent capacity"))?;
        let config = kaveon_core::ApproxMostFrequentConfig {
            buckets: u32::from_le_bytes(*buckets),
            capacity: u32::from_le_bytes(*capacity),
        };
        config.validate()?;
        let (count_bytes, mut rest) = rest
            .split_first_chunk::<8>()
            .ok_or_else(|| exec_err("truncated approx_most_frequent entry count"))?;
        let count = usize::try_from(u64::from_le_bytes(*count_bytes))
            .map_err(|_| exec_err("approx_most_frequent entry count overflow"))?;
        if count > config.capacity as usize {
            return Err(exec_err("approx_most_frequent state exceeds capacity"));
        }
        let mut state = Self::new(config);
        for _ in 0..count {
            let (length, tail) = rest
                .split_first_chunk::<8>()
                .ok_or_else(|| exec_err("truncated approx_most_frequent key length"))?;
            let length = usize::try_from(u64::from_le_bytes(*length))
                .map_err(|_| exec_err("approx_most_frequent key length overflow"))?;
            let (raw, tail) = tail
                .split_at_checked(length)
                .ok_or_else(|| exec_err("truncated approx_most_frequent key"))?;
            let key = decode_aggregate_value(raw)?;
            let (count_bytes, tail) = tail
                .split_first_chunk::<8>()
                .ok_or_else(|| exec_err("truncated approx_most_frequent counter"))?;
            let value = i64::from_le_bytes(*count_bytes);
            if key == AggregateValue::Null
                || value <= 0
                || state.counters.insert(key, value).is_some()
            {
                return Err(exec_err("invalid approx_most_frequent counter"));
            }
            rest = tail;
        }
        if !rest.is_empty() {
            return Err(exec_err("trailing approx_most_frequent state bytes"));
        }
        Ok(state)
    }
}

fn histogram_type(key: DataType) -> DataType {
    aggregate_map_type(key, DataType::Int64)
}
fn aggregate_map_type(key: DataType, value: DataType) -> DataType {
    DataType::Map(
        Arc::new(Field::new(
            "entries",
            DataType::Struct(
                vec![
                    Field::new("key", key, false),
                    Field::new("value", value, true),
                ]
                .into(),
            ),
            false,
        )),
        false,
    )
}

pub fn histogram_column(
    groups: Vec<Vec<(AggregateValue, i64)>>,
    output: &DataType,
) -> Result<ArrayRef> {
    let DataType::Map(entry, false) = output else {
        return Err(exec_err("expected histogram map"));
    };
    let DataType::Struct(fields) = entry.data_type() else {
        return Err(exec_err("invalid histogram entry"));
    };
    if fields.len() != 2 || fields[1].data_type() != &DataType::Int64 {
        return Err(exec_err("invalid histogram schema"));
    }
    let mut counts = Vec::new();
    let mut keys = Vec::with_capacity(groups.len());
    for group in groups {
        if group.is_empty() {
            keys.push(None);
            continue;
        }
        let mut items = Vec::with_capacity(group.len());
        for (k, n) in group {
            items.push(k);
            counts.push(n);
        }
        keys.push(Some(items));
    }
    let list = array_agg_list_column(keys, fields[0].data_type())?;
    let list = list.as_list::<i32>();
    let entries = arrow::array::StructArray::try_new(
        fields.clone(),
        vec![list.values().clone(), Arc::new(Int64Array::from(counts))],
        None,
    )?;
    Ok(Arc::new(arrow::array::MapArray::try_new(
        entry.clone(),
        list.offsets().clone(),
        entries,
        list.nulls().cloned(),
        false,
    )?))
}

const STATE_MAP_AGG: u8 = 46;
const STATE_INTERVAL: u8 = 47;
const STATE_INTERVAL_LAST: u8 = 50;
const STATE_NUMBER: u8 = 51;
const STATE_MULTIMAP: u8 = 52;
const STATE_APPROX_MOST_FREQUENT: u8 = compact_state::TAG_APPROX_MOST_FREQUENT;

pub fn interval_type(ty: &DataType) -> bool {
    matches!(
        ty,
        DataType::Interval(arrow::datatypes::IntervalUnit::YearMonth)
            | DataType::Duration(arrow::datatypes::TimeUnit::Microsecond)
    )
}

/// Accumulate base units exactly. Never round a worker's partial average.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct IntervalTotal {
    months: bool,
    average: bool,
    sum: i128,
    count: u64,
}
impl IntervalTotal {
    fn data_type(&self) -> DataType {
        if self.months {
            DataType::Interval(arrow::datatypes::IntervalUnit::YearMonth)
        } else {
            DataType::Duration(arrow::datatypes::TimeUnit::Microsecond)
        }
    }
    fn tag(&self) -> u8 {
        STATE_INTERVAL + u8::from(self.months) * 2 + u8::from(self.average)
    }
    fn add_row(&mut self, array: &ArrayRef, row: usize) -> Result<()> {
        if array.data_type() != &self.data_type() {
            return Err(exec_err("interval input type mismatch"));
        }
        if array.is_null(row) {
            return Ok(());
        }
        let unit = if self.months {
            i128::from(
                array
                    .as_primitive::<arrow::datatypes::IntervalYearMonthType>()
                    .value(row),
            )
        } else {
            i128::from(
                array
                    .as_primitive::<arrow::datatypes::DurationMicrosecondType>()
                    .value(row),
            )
        };
        self.merge(&Self {
            sum: unit,
            count: 1,
            ..*self
        })
    }
    fn merge(&mut self, other: &Self) -> Result<()> {
        if self.tag() != other.tag() {
            return Err(exec_err("incompatible interval states"));
        }
        let count = self
            .count
            .checked_add(other.count)
            .ok_or_else(|| exec_err("interval count overflow"))?;
        let sum = self
            .sum
            .checked_add(other.sum)
            .ok_or_else(|| exec_err("interval sum overflow"))?;
        self.count = count;
        self.sum = sum;
        Ok(())
    }
    fn result(&self) -> Result<Option<i64>> {
        if self.count == 0 {
            return Ok(None);
        }
        let value = if self.average {
            // Month and millisecond averages round half toward positive infinity.
            let quantum = if self.months { 1 } else { 1000 };
            let divisor = i128::from(self.count) * quantum;
            let rounded = self.sum.div_euclid(divisor)
                + i128::from(self.sum.rem_euclid(divisor) * 2 >= divisor);
            rounded
                .checked_mul(quantum)
                .ok_or_else(|| exec_err("interval average overflow"))?
        } else {
            self.sum
        };
        i64::try_from(value)
            .map(Some)
            .map_err(|_| exec_err("interval result overflow"))
    }
    fn encode(&self) -> Vec<u8> {
        let mut bytes = self.sum.to_le_bytes().to_vec();
        bytes.extend_from_slice(&self.count.to_le_bytes());
        bytes
    }
    fn decode(tag: u8, bytes: &[u8]) -> Result<Self> {
        if bytes.len() != 24 || !(STATE_INTERVAL..=STATE_INTERVAL_LAST).contains(&tag) {
            return Err(exec_err("invalid interval state"));
        }
        let sum = i128::from_le_bytes(bytes[..16].try_into().unwrap());
        let count = u64::from_le_bytes(bytes[16..].try_into().unwrap());
        let months = tag - STATE_INTERVAL >= 2;
        let (lo, hi) = if months {
            (i64::from(i32::MIN), i64::from(i32::MAX))
        } else {
            (i64::MIN, i64::MAX)
        };
        if !(i128::from(lo) * i128::from(count)..=i128::from(hi) * i128::from(count)).contains(&sum)
        {
            return Err(exec_err("invalid interval sum"));
        }
        Ok(Self {
            sum,
            count,
            months,
            average: (tag - STATE_INTERVAL) % 2 == 1,
        })
    }
}

pub fn interval_column(
    totals: impl Iterator<Item = IntervalTotal>,
    ty: &DataType,
    func: AggFunc,
) -> Result<ArrayRef> {
    let values = totals
        .map(|total| {
            if total.data_type() != *ty
                || func
                    != if total.average {
                        AggFunc::Avg
                    } else {
                        AggFunc::Sum
                    }
            {
                return Err(exec_err("interval state does not match plan"));
            }
            total.result()
        })
        .collect::<Result<Vec<_>>>()?;
    match ty {
        DataType::Interval(arrow::datatypes::IntervalUnit::YearMonth) => {
            let months = values
                .into_iter()
                .map(|v| {
                    v.map(i32::try_from)
                        .transpose()
                        .map_err(|_| exec_err("month interval overflow"))
                })
                .collect::<Result<Vec<_>>>()?;
            Ok(Arc::new(arrow::array::IntervalYearMonthArray::from(months)))
        }
        DataType::Duration(arrow::datatypes::TimeUnit::Microsecond) => Ok(Arc::new(
            arrow::array::DurationMicrosecondArray::from(values),
        )),
        _ => Err(exec_err("invalid interval result type")),
    }
}

/// One retained value per non-null key, including a first value of SQL NULL.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct MapAgg(AHashMap<AggregateValue, AggregateValue>);

impl MapAgg {
    pub(crate) fn growth_over(&self, previous: Option<&Self>) -> u64 {
        self.0.iter().fold(0_u64, |bytes, (key, value)| {
            if previous.is_some_and(|map| map.0.contains_key(key)) {
                return bytes;
            }
            bytes
                .saturating_add(estimated_distinct_value_bytes(key))
                .saturating_add(estimated_distinct_value_bytes(value))
        })
    }
    fn add_row(
        &mut self,
        array: &ArrayRef,
        row: usize,
        memory: Option<&OperatorMemoryAccount>,
        reservations: &mut ReservationSlab,
    ) -> Result<()> {
        // MAP_AGG supplies one pair per row. MAP_UNION supplies a range
        // of pairs, sharing the same first-value state and merge encoding.
        if array.data_type() == &DataType::Null || array.is_null(row) {
            return Ok(());
        }
        if let Some(map) = array.as_any().downcast_ref::<arrow::array::MapArray>() {
            let offsets = map.value_offsets();
            for index in offsets[row]..offsets[row + 1] {
                self.add_pair(map.entries(), index as usize, memory, reservations)?;
            }
            return Ok(());
        }
        self.add_pair(array.as_struct(), row, memory, reservations)
    }
    fn add_pair(
        &mut self,
        pair: &arrow::array::StructArray,
        row: usize,
        memory: Option<&OperatorMemoryAccount>,
        reservations: &mut ReservationSlab,
    ) -> Result<()> {
        let key = KeyedExtreme::read(pair.column(0), row)?;
        if key == AggregateValue::Null || self.0.contains_key(&key) {
            return Ok(());
        }
        let value = KeyedExtreme::read(pair.column(1), row)?;
        if let Some(account) = memory {
            reservations.reserve(
                account,
                estimated_distinct_value_bytes(&key) + estimated_distinct_value_bytes(&value),
            )?;
        }
        self.0.insert(key, value);
        Ok(())
    }
    fn merge(&mut self, other: &Self) {
        for (key, value) in &other.0 {
            self.0.entry(key.clone()).or_insert_with(|| value.clone());
        }
    }
    fn pairs(&self) -> Vec<(AggregateValue, AggregateValue)> {
        let mut pairs: Vec<_> = self.0.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        pairs.sort_unstable_by(|a, b| compare_array_agg_scalar(&a.0, &b.0, true, false));
        pairs
    }
    fn encode(&self) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        for (key, value) in self.pairs() {
            encode_group_keys_into(&[key, value], &mut bytes)?;
        }
        Ok(bytes)
    }
    fn decode(bytes: &[u8]) -> Result<Self> {
        let mut result = Self::default();
        decode_map_pairs(bytes, |key, value| {
            if result.0.insert(key, value).is_some() {
                return Err(exec_err("duplicate map aggregate key"));
            }
            Ok(())
        })?;
        Ok(result)
    }
}

// Each partial keeps the encounter order, including repeated keys. Group once
// at finalization, after all partials have been concatenated.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct MultimapAgg(Vec<(AggregateValue, AggregateValue)>);
impl MultimapAgg {
    pub(crate) fn retained_bytes(&self) -> u64 {
        self.0.iter().fold(0u64, |n, (k, v)| {
            n.saturating_add(estimated_distinct_value_bytes(k))
                .saturating_add(estimated_distinct_value_bytes(v))
        })
    }
    fn add_row(
        &mut self,
        array: &ArrayRef,
        row: usize,
        memory: Option<&OperatorMemoryAccount>,
        reservations: &mut ReservationSlab,
    ) -> Result<()> {
        let pair = array.as_struct();
        if pair.is_null(row) {
            return Ok(());
        }
        let key = KeyedExtreme::read(pair.column(0), row)?;
        if key == AggregateValue::Null {
            return Ok(());
        }
        let value = KeyedExtreme::read(pair.column(1), row)?;
        if let Some(account) = memory {
            reservations.reserve(
                account,
                estimated_distinct_value_bytes(&key) + estimated_distinct_value_bytes(&value),
            )?;
        }
        self.0.push((key, value));
        Ok(())
    }
    fn encode(&self) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        for (key, value) in &self.0 {
            encode_group_keys_into(&[key.clone(), value.clone()], &mut bytes)?;
        }
        Ok(bytes)
    }
    fn decode(bytes: &[u8]) -> Result<Self> {
        let mut result = Self::default();
        decode_map_pairs(bytes, |key, value| {
            result.0.push((key, value));
            Ok(())
        })?;
        Ok(result)
    }
}
fn decode_map_pairs(
    bytes: &[u8],
    mut push: impl FnMut(AggregateValue, AggregateValue) -> Result<()>,
) -> Result<()> {
    let mut offset = 0;
    while offset < bytes.len() {
        let start = offset;
        if read_u64(bytes, &mut offset)? != 2 {
            return Err(exec_err("invalid map aggregate pair"));
        }
        for _ in 0..2 {
            let len = usize::try_from(read_u64(bytes, &mut offset)?)
                .map_err(|_| exec_err("map entry too large"))?;
            offset = offset
                .checked_add(len)
                .filter(|end| *end <= bytes.len())
                .ok_or_else(|| exec_err("truncated map aggregate entry"))?;
        }
        let [key, value]: [AggregateValue; 2] = decode_group_keys(&bytes[start..offset])?
            .try_into()
            .map_err(|_| exec_err("invalid map aggregate entry"))?;
        if key == AggregateValue::Null {
            return Err(exec_err("null map aggregate key"));
        }
        push(key, value)?;
    }
    Ok(())
}

pub fn is_histogram_pair(ty: &DataType) -> bool {
    matches!(ty,DataType::Struct(fields) if fields.len()==2 && fields[0].name()=="histogram_value" && fields[1].name()=="weight")
}

pub fn map_agg_column(
    groups: Vec<Vec<(AggregateValue, AggregateValue)>>,
    output: &DataType,
) -> Result<ArrayRef> {
    let (DataType::Map(entry, false) | DataType::List(entry)) = output else {
        return Err(exec_err("expected map output"));
    };
    let DataType::Struct(fields) = entry.data_type() else {
        return Err(exec_err("expected map entry"));
    };
    if fields.len() != 2 {
        return Err(exec_err("invalid map entry schema"));
    }
    let mut offsets = vec![0i32];
    let mut valid = Vec::with_capacity(groups.len());
    let (mut keys, mut values) = (Vec::new(), Vec::new());
    for group in groups {
        valid.push(!group.is_empty());
        for (key, value) in group {
            keys.push(key);
            values.push(value);
        }
        offsets.push(
            i32::try_from(keys.len()).map_err(|_| exec_err("map aggregate offset overflow"))?,
        );
    }
    let column = |items: Vec<AggregateValue>, ty: &DataType| -> Result<ArrayRef> {
        if ty == &DataType::Float32 {
            let values = array_agg_list_column(vec![Some(items)], &DataType::Float64)?;
            let numbers = values
                .as_list::<i32>()
                .values()
                .as_primitive::<arrow::datatypes::Float64Type>();
            if numbers.null_count() == 0 {
                return Ok(Arc::new(arrow::array::Float32Array::from_iter_values(
                    numbers.values().iter().map(|&x| x as f32),
                )));
            }
            return Ok(arrow::compute::cast(numbers, ty)?);
        }
        if ty == &DataType::Date32 {
            let days = array_agg_list_column(vec![Some(items)], &DataType::Int32)?;
            return Ok(arrow::compute::cast(days.as_list::<i32>().values(), ty)?);
        }
        if ty == &DataType::Null {
            if items.iter().any(|v| v != &AggregateValue::Null) {
                return Err(exec_err("expected null map entries"));
            }
            return Ok(arrow::array::new_null_array(ty, items.len()));
        }
        Ok(array_agg_list_column(vec![Some(items)], ty)?
            .as_list::<i32>()
            .values()
            .clone())
    };
    if matches!(output, DataType::List(_)) {
        let pairs = arrow::array::StructArray::try_new(
            fields.clone(),
            vec![
                column(keys, fields[0].data_type())?,
                column(values, fields[1].data_type())?,
            ],
            None,
        )?;
        return Ok(Arc::new(arrow::array::ListArray::try_new(
            entry.clone(),
            arrow::buffer::OffsetBuffer::new(offsets.into()),
            Arc::new(pairs),
            Some(arrow::buffer::NullBuffer::from(valid)),
        )?));
    }
    if let DataType::List(item) = fields[1].data_type() {
        let pairs = arrow::array::StructArray::try_new(
            vec![
                fields[0].clone(),
                Arc::new(Field::new("value", item.data_type().clone(), true)),
            ]
            .into(),
            vec![
                column(keys, fields[0].data_type())?,
                column(values, item.data_type())?,
            ],
            None,
        )?;
        let entries = arrow::array::ListArray::try_new(
            Arc::new(Field::new("item", pairs.data_type().clone(), true)),
            arrow::buffer::OffsetBuffer::new(offsets.into()),
            Arc::new(pairs),
            Some(arrow::buffer::NullBuffer::from(valid)),
        )?;
        return crate::expr_eval::multimap_from_entries(&(Arc::new(entries) as ArrayRef));
    }
    let entries = arrow::array::StructArray::try_new(
        fields.clone(),
        vec![
            column(keys, fields[0].data_type())?,
            column(values, fields[1].data_type())?,
        ],
        None,
    )?;
    Ok(Arc::new(arrow::array::MapArray::try_new(
        entry.clone(),
        arrow::buffer::OffsetBuffer::new(offsets.into()),
        entries,
        Some(arrow::buffer::NullBuffer::from(valid)),
        false,
    )?))
}
const STATE_HISTOGRAM: u8 = 39;
const STATE_MIN_BY: u8 = 37;
const STATE_MAX_BY: u8 = 38;
const STATE_SLOPE: u8 = 35;
const STATE_INTERCEPT: u8 = 36;

/// A key is the presence flag. SQL NULL values can still win.
#[derive(Debug, Clone, PartialEq)]
pub struct KeyedExtreme {
    max: bool,
    kind: i32,
    reserved: u64,
    pair: [AggregateValue; 2],
}
impl KeyedExtreme {
    fn kind(t: &DataType) -> i32 {
        match t {
            DataType::Boolean => 1,
            DataType::Int32 | DataType::Date32 => 2,
            DataType::Int64 => 3,
            DataType::Float32 | DataType::Float64 => 4,
            DataType::Utf8 => 5,
            DataType::Null => 6,
            DataType::Decimal128(_, scale) => 256 + i32::from(*scale),
            _ => 0,
        }
    }
    fn new(max: bool, t: &DataType) -> Self {
        Self {
            max,
            kind: Self::kind(t),
            reserved: 0,
            pair: [AggregateValue::Null, AggregateValue::Null],
        }
    }
    fn tag(&self) -> u8 {
        if self.max { STATE_MAX_BY } else { STATE_MIN_BY }
    }
    fn wins(&self, key: &AggregateValue) -> Result<bool> {
        use AggregateValue::*;
        if matches!(key, Null) {
            return Ok(false);
        }
        let previous = &self.pair[0];
        if matches!(previous, Null) {
            return Ok(true);
        }
        if std::mem::discriminant(key) != std::mem::discriminant(previous) {
            return Err(exec_err("key type mismatch"));
        }
        if let (Float64Bits(a), Float64Bits(b)) = (key, previous) {
            let (a, b) = (f64::from_bits(*a), f64::from_bits(*b));
            if a.is_nan() || b.is_nan() {
                return Ok(b.is_nan() && !a.is_nan());
            }
            return Ok(if self.max { a > b } else { a < b });
        }
        Ok(compare_array_agg_scalar(key, previous, !self.max, false).is_lt())
    }
    fn read(a: &ArrayRef, row: usize) -> Result<AggregateValue> {
        if a.data_type() == &DataType::Null || a.is_null(row) {
            return Ok(AggregateValue::Null);
        }
        if matches!(a.data_type(), DataType::Float32 | DataType::Float64) {
            return Ok(AggregateValue::Float64Bits(extract_f64(a, row)?.to_bits()));
        }
        Ok(extract_key(a, row).into())
    }
    fn add_row(
        &mut self,
        array: &ArrayRef,
        row: usize,
        memory: Option<&OperatorMemoryAccount>,
        reservations: &mut ReservationSlab,
    ) -> Result<()> {
        let pair = array.as_struct();
        if pair.is_null(row) {
            return Ok(());
        }
        let key = Self::read(pair.column(1), row)?;
        if self.wins(&key)? {
            let next = [key, Self::read(pair.column(0), row)?];
            let bytes = next
                .iter()
                .map(|v| match v {
                    AggregateValue::Binary(s) => s.len() as u64,
                    AggregateValue::Utf8(s) => s.len() as u64,
                    _ => 0,
                })
                .sum::<u64>();
            if let Some(account) = memory
                && bytes > self.reserved
            {
                reservations.reserve(account, bytes - self.reserved)?;
                self.reserved = bytes;
            }
            self.pair = next;
        }
        Ok(())
    }
    fn merge(&mut self, other: &Self) -> Result<()> {
        if self.max != other.max || self.kind != other.kind {
            return Err(exec_err("incompatible keyed extrema"));
        }
        if self.wins(&other.pair[0])? {
            self.pair.clone_from(&other.pair)
        }
        Ok(())
    }
    fn encode(&self) -> Result<Vec<u8>> {
        let mut bytes = self.kind.to_le_bytes().to_vec();
        encode_group_keys_into(&self.pair, &mut bytes)?;
        Ok(bytes)
    }
    fn decode(bytes: &[u8], tag: u8) -> Result<Self> {
        let Some((kind, payload)) = bytes.split_first_chunk::<4>() else {
            return Err(exec_err("truncated keyed extreme"));
        };
        let pair = decode_group_keys(payload)?
            .try_into()
            .map_err(|_| exec_err("invalid keyed pair"))?;
        let state = Self {
            max: tag == STATE_MAX_BY,
            kind: i32::from_le_bytes(*kind),
            reserved: 0,
            pair,
        };
        if state.pair[0] == AggregateValue::Null && state.pair[1] != AggregateValue::Null {
            return Err(exec_err("value without order key"));
        }
        state.result()?;
        Ok(state)
    }
    fn result(&self) -> Result<FinalAggregateValue> {
        use AggregateValue::*;
        use FinalAggregateValue as F;
        Ok(match (self.kind, &self.pair[1]) {
            (1, Bool(b)) => F::Boolean(Some(*b)),
            (1, Null) => F::Boolean(None),
            (2, Int32(n)) => F::Integer(Some(i128::from(*n))),
            (3, Int64(n)) => F::Integer(Some(i128::from(*n))),
            (2 | 3, Null) => F::Integer(None),
            (4, Float64Bits(v)) => F::Numeric(Some(f64::from_bits(*v))),
            (4, Null) => F::Numeric(None),
            (5, Utf8(s)) => F::Utf8(Some(s.clone())),
            (5, Null) => F::Utf8(None),
            (6, Null) => F::Null,
            (k, Decimal128(v, scale)) if k == 256 + i32::from(*scale) => {
                F::Decimal(Some(*v), *scale)
            }
            (k @ 128..=383, Null) => F::Decimal(None, (k - 256) as i8),
            _ => return Err(exec_err("invalid keyed value type")),
        })
    }
}

/// Mergeable statistics. Each accumulator takes constant space per group.
/// Tags are shared by the compact and Arrow partial-state formats.
const STATE_CORR: u8 = 40;
const STATE_COVAR_POP: u8 = 41;
const STATE_COVAR_SAMP: u8 = 42;
const STATE_GEOMETRIC_MEAN: u8 = 43;
const STATE_SKEWNESS: u8 = 44;
const STATE_KURTOSIS: u8 = 45;

#[derive(Debug, Clone, PartialEq)]
pub enum DistributionState {
    Paired {
        function: AggFunc,
        moments: RegressionState,
        yy: f64,
    },
    LogMean {
        count: u64,
        sum: f64,
    },
    Higher {
        kurtosis: bool,
        count: u64,
        mean: f64,
        m2: f64,
        m3: f64,
        m4: f64,
    },
}

impl DistributionState {
    fn new(function: AggFunc) -> Self {
        match function {
            AggFunc::Corr | AggFunc::CovarPop | AggFunc::CovarSamp => Self::Paired {
                function,
                moments: RegressionState::default(),
                yy: 0.0,
            },
            AggFunc::GeometricMean => Self::LogMean { count: 0, sum: 0.0 },
            AggFunc::Kurtosis | AggFunc::Skewness => Self::Higher {
                kurtosis: function == AggFunc::Kurtosis,
                count: 0,
                mean: 0.0,
                m2: 0.0,
                m3: 0.0,
                m4: 0.0,
            },
            _ => unreachable!("validated statistical aggregate"),
        }
    }

    fn add_row(&mut self, array: &ArrayRef, row: usize) -> Result<()> {
        if array.is_null(row) {
            return Ok(());
        }
        match self {
            Self::Paired { moments, yy, .. } => {
                let pair = array.as_struct();
                // SQL passes (dependent, independent), matching the regression state.
                let (y, x) = (pair.column(0), pair.column(1));
                if x.is_null(row) || y.is_null(row) {
                    return Ok(());
                }
                let (x, y) = (extract_f64(x, row)?, extract_f64(y, row)?);
                let dy = y - moments.mean_y;
                moments.add(x, y)?;
                *yy += dy * (y - moments.mean_y);
            }
            Self::LogMean { count, sum } => {
                let x = extract_f64(array, row)?;
                *count = count
                    .checked_add(1)
                    .ok_or_else(|| exec_err("geometric mean count overflow"))?;
                *sum += x.ln();
            }
            Self::Higher {
                count,
                mean,
                m2,
                m3,
                m4,
                ..
            } => {
                let delta = extract_f64(array, row)? - *mean;
                let previous = *count as f64;
                *count = count
                    .checked_add(1)
                    .ok_or_else(|| exec_err("moment count overflow"))?;
                let n = *count as f64;
                let step = delta / n;
                let square = step * step;
                let term = delta * step * previous;
                // Update in descending order so every term reads the previous moments.
                *m4 +=
                    term * square * (n * n - 3.0 * n + 3.0) + 6.0 * square * *m2 - 4.0 * step * *m3;
                *m3 += term * step * (n - 2.0) - 3.0 * step * *m2;
                *m2 += term;
                *mean += step;
            }
        }
        Ok(())
    }

    fn merge(&mut self, other: &Self) -> Result<()> {
        if self.tag() != other.tag() {
            return Err(exec_err("statistical aggregate state mismatch"));
        }
        match (self, other) {
            (
                Self::Paired { moments: a, yy, .. },
                Self::Paired {
                    moments: b, yy: by, ..
                },
            ) => {
                if b.count == 0 {
                    return Ok(());
                }
                let delta = b.mean_y - a.mean_y;
                let left = a.count;
                a.merge(b)?;
                if left == 0 {
                    *yy = *by
                } else {
                    *yy += by + delta * delta * (left as f64 * (b.count as f64 / a.count as f64));
                }
            }
            (Self::LogMean { count, sum }, Self::LogMean { count: n, sum: s }) => {
                *count = count
                    .checked_add(*n)
                    .ok_or_else(|| exec_err("geometric mean count overflow"))?;
                *sum += s;
            }
            (
                Self::Higher {
                    count,
                    mean,
                    m2,
                    m3,
                    m4,
                    ..
                },
                Self::Higher {
                    count: k,
                    mean: other_mean,
                    m2: b2,
                    m3: b3,
                    m4: b4,
                    ..
                },
            ) => {
                if *k == 0 {
                    return Ok(());
                }
                if *count == 0 {
                    (*count, *mean, *m2, *m3, *m4) = (*k, *other_mean, *b2, *b3, *b4);
                    return Ok(());
                }
                let a = *count as f64;
                let b = *k as f64;
                *count = count
                    .checked_add(*k)
                    .ok_or_else(|| exec_err("moment count overflow"))?;
                let n = *count as f64;
                let d = other_mean - *mean;
                let step = d / n;
                let sq = step * step;
                let term = d * step * a * b;
                // Combine centered sums, including the separation between partition means.
                *m4 += b4
                    + term * sq * (a * a - a * b + b * b)
                    + 6.0 * sq * (a * a * b2 + b * b * *m2)
                    + 4.0 * step * (a * b3 - b * *m3);
                *m3 += b3 + term * step * (a - b) + 3.0 * step * (a * b2 - b * *m2);
                *m2 += b2 + term;
                *mean += step * b;
            }
            _ => return Err(exec_err("statistical aggregate layout mismatch")),
        }
        Ok(())
    }

    fn result(&self) -> Option<f64> {
        match self {
            Self::Paired {
                moments: m,
                function,
                yy,
            } => match function {
                AggFunc::Corr => {
                    // Separate divisions preserve the client-visible rounding order.
                    let corr = m.xy / m.xx.sqrt() / yy.sqrt();
                    corr.is_finite().then_some(corr)
                }
                AggFunc::CovarPop if m.count > 0 => Some(m.xy / m.count as f64),
                AggFunc::CovarSamp if m.count > 1 => Some(m.xy / (m.count - 1) as f64),
                _ => None,
            },
            Self::LogMean { count, sum } => (*count > 0).then(|| (sum / *count as f64).exp()),
            Self::Higher {
                count,
                kurtosis,
                m2,
                m3,
                m4,
                ..
            } => {
                let n = *count as f64;
                if *kurtosis {
                    (n >= 4.0).then(|| {
                        (n - 1.0) * n * (n + 1.0) / ((n - 2.0) * (n - 3.0)) * m4 / (m2 * m2)
                            - 3.0 * (n - 1.0) * (n - 1.0) / ((n - 2.0) * (n - 3.0))
                    })
                } else {
                    (n >= 3.0).then(|| n.sqrt() * m3 / m2.powf(1.5))
                }
            }
        }
    }

    fn tag(&self) -> u8 {
        match self {
            Self::Paired {
                function: AggFunc::Corr,
                ..
            } => STATE_CORR,
            Self::Paired {
                function: AggFunc::CovarPop,
                ..
            } => STATE_COVAR_POP,
            Self::Paired { .. } => STATE_COVAR_SAMP,
            Self::LogMean { .. } => STATE_GEOMETRIC_MEAN,
            Self::Higher { kurtosis: true, .. } => STATE_KURTOSIS,
            Self::Higher { .. } => STATE_SKEWNESS,
        }
    }
    fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        match self {
            Self::Paired { moments, yy, .. } => {
                bytes.extend(moments.encode());
                bytes.extend(yy.to_le_bytes());
            }
            Self::LogMean { count, sum } => {
                bytes.extend(count.to_le_bytes());
                bytes.extend(sum.to_le_bytes());
            }
            Self::Higher {
                count,
                mean,
                m2,
                m3,
                m4,
                ..
            } => {
                bytes.extend(count.to_le_bytes());
                for v in [mean, m2, m3, m4] {
                    bytes.extend(v.to_le_bytes());
                }
            }
        }
        bytes
    }
    fn decode(tag: u8, bytes: &[u8]) -> Result<Self> {
        let val = |i: usize| f64::from_le_bytes(bytes[i..i + 8].try_into().unwrap());
        let count = || u64::from_le_bytes(bytes[..8].try_into().unwrap());
        Ok(match (tag, bytes.len()) {
            (STATE_CORR | STATE_COVAR_POP | STATE_COVAR_SAMP, 48) => Self::Paired {
                function: match tag {
                    STATE_CORR => AggFunc::Corr,
                    STATE_COVAR_POP => AggFunc::CovarPop,
                    _ => AggFunc::CovarSamp,
                },
                moments: RegressionState::decode(&bytes[..40], false)?,
                yy: val(40),
            },
            (STATE_GEOMETRIC_MEAN, 16) => Self::LogMean {
                count: count(),
                sum: val(8),
            },
            (STATE_SKEWNESS | STATE_KURTOSIS, 40) => Self::Higher {
                kurtosis: tag == STATE_KURTOSIS,
                count: count(),
                mean: val(8),
                m2: val(16),
                m3: val(24),
                m4: val(32),
            },
            _ => return Err(exec_err("invalid statistical state payload")),
        })
    }
}

/// Paired centered moments. Merging preserves the between-partition term,
/// even when neither partition has enough observations for a slope.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RegressionState {
    intercept: bool,
    count: u64,
    mean_x: f64,
    mean_y: f64,
    xx: f64,
    xy: f64,
}

impl RegressionState {
    fn add_row(&mut self, input: &ArrayRef, row: usize) -> Result<()> {
        let pair = input.as_struct();
        let (y, x) = (pair.column(0), pair.column(1));
        if !pair.is_null(row) && !x.is_null(row) && !y.is_null(row) {
            self.add(extract_f64(x, row)?, extract_f64(y, row)?)?;
        }
        Ok(())
    }

    fn add(&mut self, x: f64, y: f64) -> Result<()> {
        self.count = self
            .count
            .checked_add(1)
            .ok_or_else(|| exec_err("regression count overflow"))?;
        let dx = x - self.mean_x;
        self.mean_x += dx / self.count as f64;
        self.mean_y += (y - self.mean_y) / self.count as f64;
        self.xx += dx * (x - self.mean_x);
        self.xy += dx * (y - self.mean_y);
        Ok(())
    }

    fn merge(&mut self, other: &Self) -> Result<()> {
        if self.intercept != other.intercept {
            return Err(exec_err("regression state mismatch"));
        }
        if other.count == 0 {
            return Ok(());
        }
        if self.count == 0 {
            *self = other.clone();
            return Ok(());
        }
        let count = self
            .count
            .checked_add(other.count)
            .ok_or_else(|| exec_err("regression count overflow"))?;
        let dx = other.mean_x - self.mean_x;
        let dy = other.mean_y - self.mean_y;
        let fraction = other.count as f64 / count as f64;
        let weight = self.count as f64 * fraction;
        self.xx += other.xx + dx * dx * weight;
        self.xy += other.xy + dx * dy * weight;
        self.mean_x += dx * fraction;
        self.mean_y += dy * fraction;
        self.count = count;
        Ok(())
    }

    fn result(&self) -> Option<f64> {
        if self.count < 2 || self.xx <= 0.0 {
            return None;
        }
        let slope = self.xy / self.xx;
        let v = if self.intercept {
            self.mean_y - slope * self.mean_x
        } else {
            slope
        };
        v.is_finite().then_some(v)
    }

    fn encode(&self) -> [u8; 40] {
        let mut out = [0; 40];
        out[..8].copy_from_slice(&self.count.to_le_bytes());
        for (bytes, v) in out[8..].as_chunks_mut::<8>().0.iter_mut().zip([
            self.mean_x,
            self.mean_y,
            self.xx,
            self.xy,
        ]) {
            bytes.copy_from_slice(&v.to_le_bytes());
        }
        out
    }

    fn decode(bytes: &[u8], intercept: bool) -> Result<Self> {
        let bytes: &[u8; 40] = bytes
            .try_into()
            .map_err(|_| exec_err("invalid regression payload"))?;
        let val = |i: usize| f64::from_le_bytes(bytes[i..i + 8].try_into().unwrap());
        Ok(Self {
            intercept,
            count: u64::from_le_bytes(bytes[..8].try_into().unwrap()),
            mean_x: val(8),
            mean_y: val(16),
            xx: val(24),
            xy: val(32),
        })
    }
}

const STATE_BOOL_AND: u8 = 23;
const STATE_BOOL_OR: u8 = 24;
const STATE_MOMENTS: u8 = 25;
const STATE_ARRAY_AGG: u8 = 26;
const STATE_ARRAY_AGG_DISTINCT: u8 = 27;
const STATE_MOMENTS_DISTINCT: u8 = 29;

fn state_layout(states: &[AggregateState]) -> Result<Vec<(u8, Option<i8>)>> {
    if states.is_empty() {
        return Err(exec_err(
            "grouped aggregate state requires at least one accumulator",
        ));
    }
    Ok(states
        .iter()
        .map(|state| {
            (
                match state {
                    AggregateState::DecimalSum { .. } => STATE_DECIMAL_SUM,
                    AggregateState::DecimalAvg { .. } => STATE_DECIMAL_AVG,
                    AggregateState::Exact {
                        function, distinct, ..
                    } => {
                        14 + match function {
                            AggFunc::Sum => 0,
                            AggFunc::Min => 1,
                            AggFunc::Max => 2,
                            _ => 3,
                        } + u8::from(distinct.is_some()) * 4
                    }
                    AggregateState::IntegerSum { .. } => STATE_INTEGER_SUM,
                    AggregateState::Histogram(_) => STATE_HISTOGRAM,
                    AggregateState::ApproxMostFrequent(_) => STATE_APPROX_MOST_FREQUENT,
                    AggregateState::MapAgg(_) => STATE_MAP_AGG,
                    AggregateState::MultimapAgg(_) => STATE_MULTIMAP,
                    AggregateState::Interval(t) => t.tag(),
                    AggregateState::Number(_) => STATE_NUMBER,
                    AggregateState::Keyed(state) => state.tag(),
                    AggregateState::Distribution(state) => state.tag(),
                    AggregateState::Regression(state) => {
                        if state.intercept {
                            STATE_INTERCEPT
                        } else {
                            STATE_SLOPE
                        }
                    }
                    AggregateState::BitwiseAnd(_) => STATE_BITWISE_AND_AGG,
                    AggregateState::BitwiseOr(_) => STATE_BITWISE_OR_AGG,
                    AggregateState::BitwiseXor(_) => STATE_BITWISE_XOR_AGG,
                    AggregateState::IntegerMin(_) => STATE_INTEGER_MIN,
                    AggregateState::IntegerMax(_) => STATE_INTEGER_MAX,
                    AggregateState::IntegerSumDistinct(_) => STATE_INTEGER_SUM_DISTINCT,
                    AggregateState::Sum { .. } => STATE_SUM,
                    AggregateState::Count(_) => STATE_COUNT,
                    AggregateState::Min(_) => STATE_MIN,
                    AggregateState::Max(_) => STATE_MAX,
                    AggregateState::BoolAnd(_) => STATE_BOOL_AND,
                    AggregateState::BoolOr(_) => STATE_BOOL_OR,
                    AggregateState::Utf8Min(_) => STATE_UTF8_MIN,
                    AggregateState::Utf8Max(_) => STATE_UTF8_MAX,
                    AggregateState::StringAgg { .. } => STATE_STRING_AGG,
                    AggregateState::ArrayAgg {
                        distinct_values: Some(_),
                        ..
                    } => STATE_ARRAY_AGG_DISTINCT,
                    AggregateState::ArrayAgg { .. } => STATE_ARRAY_AGG,
                    AggregateState::Avg { .. } => STATE_AVG,
                    AggregateState::MomentsDistinct(_) => STATE_MOMENTS_DISTINCT,
                    AggregateState::Moments { .. } => STATE_MOMENTS,
                    AggregateState::CountDistinct(_) => STATE_COUNT_DISTINCT,
                    AggregateState::SumDistinct(_) => STATE_SUM_DISTINCT,
                    AggregateState::AvgDistinct(_) => STATE_AVG_DISTINCT,
                    AggregateState::ApproxDistinct(_) => STATE_APPROX_DISTINCT,
                    AggregateState::TrinoHyperLogLog(_) => STATE_TRINO_HLL,
                    AggregateState::MergeHll(_) => STATE_MERGE_HLL,
                    AggregateState::ApproxPercentile { .. } => STATE_APPROX_PERCENTILE,
                    AggregateState::DistinctSketch(_) => STATE_DISTINCT_SKETCH,
                    AggregateState::ColumnReadProfile(_) => STATE_COLUMN_PROFILE,
                },
                match state {
                    AggregateState::DecimalSum { scale, .. }
                    | AggregateState::DecimalAvg { scale, .. } => Some(*scale),
                    AggregateState::Exact { scale, .. } => *scale,
                    _ => None,
                },
            )
        })
        .collect())
}

pub fn finalize_grouped_aggregate_states(
    groups: &[GroupedAggregateState],
) -> Result<Vec<FinalizedAggregateGroup>> {
    groups
        .iter()
        .map(|group| {
            let values = group
                .states
                .iter()
                .map(|state| match state {
                    AggregateState::Exact { scale, .. } => {
                        state.exact_result().map(|value| match scale {
                            Some(scale) => FinalAggregateValue::Decimal(value, *scale),
                            None => FinalAggregateValue::Integer(value),
                        })
                    }
                    AggregateState::DecimalSum { sum, count, scale } => Ok(
                        FinalAggregateValue::Decimal((*count > 0).then_some(*sum), *scale),
                    ),
                    AggregateState::DecimalAvg { sum, count, scale } => {
                        Ok(FinalAggregateValue::Decimal(
                            (*count > 0)
                                .then(|| rounded_decimal_average(*sum, *count))
                                .transpose()?,
                            *scale,
                        ))
                    }
                    AggregateState::IntegerSum { .. }
                    | AggregateState::BitwiseAnd(_)
                    | AggregateState::BitwiseOr(_)
                    | AggregateState::BitwiseXor(_)
                    | AggregateState::IntegerMin(_)
                    | AggregateState::IntegerMax(_)
                    | AggregateState::IntegerSumDistinct(_) => {
                        state.integer_result().map(FinalAggregateValue::Integer)
                    }
                    AggregateState::Count(_)
                    | AggregateState::CountDistinct(_)
                    | AggregateState::ApproxDistinct(_) => {
                        state.count_result().map(FinalAggregateValue::Count)
                    }
                    AggregateState::BoolAnd(_) | AggregateState::BoolOr(_) => {
                        state.boolean_result().map(FinalAggregateValue::Boolean)
                    }
                    AggregateState::ApproxPercentile {
                        percentiles: Percentiles { list: true, .. },
                        ..
                    } => state
                        .percentile_result()
                        .map(FinalAggregateValue::NumericList),
                    AggregateState::Histogram(h) => Ok(FinalAggregateValue::Histogram(h.pairs())),
                    AggregateState::ApproxMostFrequent(h) => {
                        Ok(FinalAggregateValue::MapAgg(h.pairs()))
                    }
                    AggregateState::MapAgg(h) => Ok(FinalAggregateValue::MapAgg(h.pairs())),
                    AggregateState::MultimapAgg(h) => Ok(FinalAggregateValue::MapAgg(h.0.clone())),
                    AggregateState::Interval(t) => Ok(FinalAggregateValue::Interval(*t)),
                    AggregateState::Number(t) => Ok(FinalAggregateValue::Number(t.result())),
                    AggregateState::Keyed(k) => k.result(),
                    AggregateState::ArrayAgg { .. } => {
                        state.array_agg_result().map(FinalAggregateValue::ArrayList)
                    }
                    AggregateState::Utf8Min(_)
                    | AggregateState::Utf8Max(_)
                    | AggregateState::StringAgg { .. }
                    | AggregateState::TrinoHyperLogLog(_)
                    | AggregateState::MergeHll(_)
                    | AggregateState::DistinctSketch(_)
                    | AggregateState::ColumnReadProfile(_) => {
                        state.utf8_result().map(FinalAggregateValue::Utf8)
                    }
                    AggregateState::SumDistinct(_) | AggregateState::AvgDistinct(_) => {
                        state.numeric_result().map(FinalAggregateValue::Numeric)
                    }
                    _ => state.numeric_result().map(FinalAggregateValue::Numeric),
                })
                .collect::<Result<Vec<_>>>()?;
            Ok(FinalizedAggregateGroup {
                group_keys: group.group_keys.clone(),
                values,
            })
        })
        .collect()
}

fn grouped_state_schema() -> SchemaRef {
    let metadata = HashMap::from([(
        GROUPED_STATE_VERSION_KEY.to_owned(),
        GROUPED_STATE_VERSION.to_owned(),
    )]);
    Arc::new(Schema::new_with_metadata(
        vec![
            Field::new("group_keys", DataType::Binary, false),
            Field::new("aggregate_states", DataType::Binary, false),
        ],
        metadata,
    ))
}

fn validate_grouped_state_schema(schema: &SchemaRef) -> Result<()> {
    let expected = grouped_state_schema();
    if schema.fields().len() != expected.fields().len()
        || schema.fields().iter().zip(expected.fields()).any(|(a, b)| {
            a.name() != b.name()
                || a.data_type() != b.data_type()
                || a.is_nullable() != b.is_nullable()
        })
        || schema
            .metadata()
            .get(GROUPED_STATE_VERSION_KEY)
            .map(String::as_str)
            != Some(GROUPED_STATE_VERSION)
    {
        return Err(exec_err(
            "incompatible grouped aggregate state Arrow schema",
        ));
    }
    Ok(())
}

fn encode_group_keys(keys: &[AggregateValue]) -> Result<Vec<u8>> {
    let mut output = Vec::new();
    encode_group_keys_into(keys, &mut output)?;
    Ok(output)
}

fn encode_group_keys_into(keys: &[AggregateValue], output: &mut Vec<u8>) -> Result<()> {
    write_u64(output, keys.len())?;
    for key in keys {
        // Length prefix first, filled in once the value is written.
        let length_at = output.len();
        write_u64(output, 0)?;
        if matches!(key, AggregateValue::Null) {
            output.push(VALUE_NULL);
        } else {
            encode_aggregate_value_into(key, output)?;
        }
        let length = (output.len() - length_at - 8) as u64;
        output[length_at..length_at + 8].copy_from_slice(&length.to_le_bytes());
    }
    Ok(())
}

fn take_compact_group_key_bytes<'a>(input: &mut &'a [u8], length: usize) -> Result<&'a [u8]> {
    if length > input.len() {
        return Err(exec_err("truncated compact aggregate group key"));
    }
    let (head, tail) = input.split_at(length);
    *input = tail;
    Ok(head)
}

pub(crate) fn decode_group_keys(bytes: &[u8]) -> Result<Vec<AggregateValue>> {
    if bytes.starts_with(crate::columnar_aggregate::FIXED_KEY_MAGIC) {
        let mut input = &bytes[crate::columnar_aggregate::FIXED_KEY_MAGIC.len()..];
        let count = *take_compact_group_key_bytes(&mut input, 1)?
            .first()
            .unwrap() as usize;
        let tagged = input.len() != count * 8 && input.len() != count * 4 && input.len() != count;
        let tags = if tagged {
            Some(
                (0..count)
                    .map(|_| {
                        Ok(*take_compact_group_key_bytes(&mut input, 1)?
                            .first()
                            .unwrap())
                    })
                    .collect::<Result<Vec<_>>>()?,
            )
        } else {
            None
        };
        let mut keys = Vec::with_capacity(count);
        for position in 0..count {
            let tag = tags.as_ref().map(|tags| tags[position]);
            keys.push(match tag {
                None if input.len() == (count - position) * 8 => {
                    AggregateValue::Int64(i64::from_le_bytes(
                        take_compact_group_key_bytes(&mut input, 8)?
                            .try_into()
                            .unwrap(),
                    ))
                }
                None if input.len() == (count - position) * 4 => {
                    AggregateValue::Int32(i32::from_le_bytes(
                        take_compact_group_key_bytes(&mut input, 4)?
                            .try_into()
                            .unwrap(),
                    ))
                }
                None if input.len() == count - position => AggregateValue::Bool(
                    match *take_compact_group_key_bytes(&mut input, 1)?
                        .first()
                        .unwrap()
                    {
                        0 => false,
                        1 => true,
                        _ => return Err(exec_err("invalid fixed boolean aggregate key")),
                    },
                ),
                Some(crate::columnar_aggregate::COMPACT_KEY_INT64) => {
                    AggregateValue::Int64(i64::from_le_bytes(
                        take_compact_group_key_bytes(&mut input, 8)?
                            .try_into()
                            .unwrap(),
                    ))
                }
                Some(crate::columnar_aggregate::COMPACT_KEY_INT32) => {
                    AggregateValue::Int32(i32::from_le_bytes(
                        take_compact_group_key_bytes(&mut input, 4)?
                            .try_into()
                            .unwrap(),
                    ))
                }
                Some(crate::columnar_aggregate::COMPACT_KEY_BOOL) => AggregateValue::Bool(
                    match *take_compact_group_key_bytes(&mut input, 1)?
                        .first()
                        .unwrap()
                    {
                        0 => false,
                        1 => true,
                        _ => return Err(exec_err("invalid fixed boolean aggregate key")),
                    },
                ),
                _ => return Err(exec_err("unknown fixed aggregate group key type")),
            });
        }
        if !input.is_empty() {
            return Err(exec_err("aggregate group key has trailing fixed bytes"));
        }
        return Ok(keys);
    }
    if bytes.starts_with(crate::columnar_aggregate::COMPACT_KEY_MAGIC) {
        let mut input = &bytes[crate::columnar_aggregate::COMPACT_KEY_MAGIC.len()..];
        let count = *take_compact_group_key_bytes(&mut input, 1)?
            .first()
            .unwrap() as usize;
        let mut keys = Vec::with_capacity(count);
        for position in 0..count {
            let tag = *take_compact_group_key_bytes(&mut input, 1)?
                .first()
                .unwrap();
            let present = *take_compact_group_key_bytes(&mut input, 1)?
                .first()
                .unwrap();
            if present == 0 {
                keys.push(AggregateValue::Null);
                continue;
            }
            if present != 1 {
                return Err(exec_err("invalid compact aggregate group key null flag"));
            }
            let value = match tag {
                crate::columnar_aggregate::COMPACT_KEY_INT64 => {
                    AggregateValue::Int64(i64::from_le_bytes(
                        take_compact_group_key_bytes(&mut input, 8)?
                            .try_into()
                            .unwrap(),
                    ))
                }
                crate::columnar_aggregate::COMPACT_KEY_INT32 => {
                    AggregateValue::Int32(i32::from_le_bytes(
                        take_compact_group_key_bytes(&mut input, 4)?
                            .try_into()
                            .unwrap(),
                    ))
                }
                crate::columnar_aggregate::COMPACT_KEY_BOOL => {
                    match *take_compact_group_key_bytes(&mut input, 1)?
                        .first()
                        .unwrap()
                    {
                        0 => AggregateValue::Bool(false),
                        1 => AggregateValue::Bool(true),
                        _ => return Err(exec_err("invalid compact boolean aggregate key")),
                    }
                }
                crate::columnar_aggregate::COMPACT_KEY_TEXT => {
                    let payload = if position + 1 == count {
                        let all = input;
                        input = &[];
                        all
                    } else {
                        let length = u32::from_le_bytes(
                            take_compact_group_key_bytes(&mut input, 4)?
                                .try_into()
                                .unwrap(),
                        ) as usize;
                        take_compact_group_key_bytes(&mut input, length)?
                    };
                    AggregateValue::Utf8(
                        std::str::from_utf8(payload)
                            .map_err(|_| exec_err("compact aggregate group key is not UTF-8"))?
                            .to_owned(),
                    )
                }
                _ => return Err(exec_err("unknown compact aggregate group key type")),
            };
            keys.push(value);
        }
        if !input.is_empty() {
            return Err(exec_err("compact aggregate group key has trailing bytes"));
        }
        return Ok(keys);
    }
    let mut offset = 0;
    let key_count = usize::try_from(read_u64(bytes, &mut offset)?)
        .map_err(|_| exec_err("aggregate group key count is too large"))?;
    if key_count > bytes.len().saturating_sub(offset) / 9 {
        return Err(exec_err(
            "aggregate group key count exceeds encoded payload",
        ));
    }
    let mut keys = Vec::with_capacity(key_count);
    for _ in 0..key_count {
        let length = usize::try_from(read_u64(bytes, &mut offset)?)
            .map_err(|_| exec_err("aggregate group key is too large"))?;
        let end = offset
            .checked_add(length)
            .ok_or_else(|| exec_err("aggregate group key length overflow"))?;
        let encoded = bytes
            .get(offset..end)
            .ok_or_else(|| exec_err("truncated aggregate group key"))?;
        keys.push(decode_aggregate_value(encoded)?);
        offset = end;
    }
    if offset != bytes.len() {
        return Err(exec_err("aggregate group keys contain trailing bytes"));
    }
    Ok(keys)
}

/// Encodes mergeable aggregate accumulators as a versioned Arrow IPC stream.
///
/// AVG retains both sum and count so final aggregation remains weighted, while
/// COUNT DISTINCT retains every typed value for an exact union on the receiver.
pub fn encode_aggregate_states(states: &[AggregateState]) -> Result<Vec<u8>> {
    let schema = aggregate_state_schema();
    let mut kinds = Vec::with_capacity(states.len());
    let mut sums = Vec::with_capacity(states.len());
    let mut counts = Vec::with_capacity(states.len());
    let mut extrema = Vec::with_capacity(states.len());
    let mut distinct_payloads = Vec::with_capacity(states.len());

    for state in states {
        match state {
            AggregateState::Exact {
                function,
                scale,
                value,
                distinct,
            } => {
                let mut payload = vec![
                    AggregateValue::Int32(match function {
                        AggFunc::Sum => 0,
                        AggFunc::Min => 1,
                        AggFunc::Max => 2,
                        AggFunc::Avg => 3,
                        _ => return Err(exec_err("invalid exact aggregate")),
                    }),
                    AggregateValue::Int32(scale.map_or(256, i32::from)),
                    AggregateValue::Bool(distinct.is_some()),
                    value.map_or(AggregateValue::Null, |n| AggregateValue::Decimal128(n, 0)),
                ];
                if let Some(values) = distinct {
                    let mut encoded = values
                        .iter()
                        .map(|v| Ok((encode_aggregate_value(v)?, v.clone())))
                        .collect::<Result<Vec<_>>>()?;
                    encoded.sort_by(|a, b| a.0.cmp(&b.0));
                    payload.extend(encoded.into_iter().map(|(_, v)| v));
                }
                kinds.push(14);
                sums.push(None);
                counts.push(None);
                extrema.push(None);
                distinct_payloads.push(Some(encode_group_keys(&payload)?));
            }
            AggregateState::IntegerSum { sum, count } => {
                kinds.push(STATE_INTEGER_SUM);
                sums.push(None);
                counts.push(Some(*count));
                extrema.push(None);
                distinct_payloads.push(Some(encode_aggregate_value(&AggregateValue::Decimal128(
                    *sum, 0,
                ))?));
            }
            AggregateState::Number(t) => {
                kinds.push(STATE_NUMBER);
                sums.push(None);
                counts.push(None);
                extrema.push(None);
                distinct_payloads.push(Some(t.encode()));
            }
            AggregateState::Interval(t) => {
                kinds.push(t.tag());
                sums.push(None);
                counts.push(None);
                extrema.push(None);
                distinct_payloads.push(Some(t.encode()));
            }
            AggregateState::MultimapAgg(h) => {
                kinds.push(STATE_MULTIMAP);
                sums.push(None);
                counts.push(None);
                extrema.push(None);
                distinct_payloads.push(Some(h.encode()?));
            }
            AggregateState::MapAgg(h) => {
                kinds.push(STATE_MAP_AGG);
                sums.push(None);
                counts.push(None);
                extrema.push(None);
                distinct_payloads.push(Some(h.encode()?));
            }

            AggregateState::Histogram(h) => {
                kinds.push(STATE_HISTOGRAM);
                sums.push(None);
                counts.push(None);
                extrema.push(None);
                distinct_payloads.push(Some(h.encode()?));
            }
            AggregateState::ApproxMostFrequent(h) => {
                kinds.push(STATE_APPROX_MOST_FREQUENT);
                sums.push(None);
                counts.push(None);
                extrema.push(None);
                distinct_payloads.push(Some(h.encode()?));
            }
            AggregateState::Keyed(state) => {
                kinds.push(state.tag());
                sums.push(None);
                counts.push(None);
                extrema.push(None);
                distinct_payloads.push(Some(state.encode()?));
            }
            AggregateState::Distribution(state) => {
                kinds.push(state.tag());
                sums.push(None);
                counts.push(None);
                extrema.push(None);
                distinct_payloads.push(Some(state.encode()));
            }
            AggregateState::Regression(state) => {
                kinds.push(if state.intercept {
                    STATE_INTERCEPT
                } else {
                    STATE_SLOPE
                });
                sums.push(None);
                counts.push(None);
                extrema.push(None);
                distinct_payloads.push(Some(state.encode().to_vec()));
            }
            AggregateState::BitwiseAnd(value)
            | AggregateState::BitwiseOr(value)
            | AggregateState::BitwiseXor(value)
            | AggregateState::IntegerMin(value)
            | AggregateState::IntegerMax(value) => {
                kinds.push(match state {
                    AggregateState::BitwiseAnd(_) => STATE_BITWISE_AND_AGG,
                    AggregateState::BitwiseOr(_) => STATE_BITWISE_OR_AGG,
                    AggregateState::BitwiseXor(_) => STATE_BITWISE_XOR_AGG,
                    AggregateState::IntegerMin(_) => STATE_INTEGER_MIN,
                    _ => STATE_INTEGER_MAX,
                });
                sums.push(None);
                counts.push(None);
                extrema.push(None);
                distinct_payloads.push(
                    value
                        .map(|value| encode_aggregate_value(&AggregateValue::Int64(value)))
                        .transpose()?,
                );
            }
            AggregateState::DecimalSum { sum, count, scale } => {
                kinds.push(STATE_DECIMAL_SUM);
                sums.push(None);
                counts.push(Some(*count));
                extrema.push(None);
                distinct_payloads.push(Some(encode_aggregate_value(&AggregateValue::Decimal128(
                    *sum, *scale,
                ))?));
            }
            AggregateState::DecimalAvg { sum, count, scale } => {
                kinds.push(STATE_DECIMAL_AVG);
                sums.push(None);
                counts.push(Some(*count));
                extrema.push(None);
                distinct_payloads.push(Some(encode_aggregate_value(&AggregateValue::Decimal128(
                    *sum, *scale,
                ))?));
            }
            AggregateState::Sum { sum, count } => {
                kinds.push(STATE_SUM);
                sums.push(Some(*sum));
                counts.push(Some(*count));
                extrema.push(None);
                distinct_payloads.push(None);
            }
            AggregateState::Count(count) => {
                kinds.push(STATE_COUNT);
                sums.push(None);
                counts.push(Some(*count));
                extrema.push(None);
                distinct_payloads.push(None);
            }
            AggregateState::BoolAnd(value) | AggregateState::BoolOr(value) => {
                kinds.push(if matches!(state, AggregateState::BoolAnd(_)) {
                    STATE_BOOL_AND
                } else {
                    STATE_BOOL_OR
                });
                sums.push(None);
                counts.push(None);
                extrema.push(None);
                distinct_payloads.push(
                    value
                        .map(|value| encode_aggregate_value(&AggregateValue::Bool(value)))
                        .transpose()?,
                );
            }
            AggregateState::Min(value) => {
                kinds.push(STATE_MIN);
                sums.push(None);
                counts.push(None);
                extrema.push(*value);
                distinct_payloads.push(None);
            }
            AggregateState::Max(value) => {
                kinds.push(STATE_MAX);
                sums.push(None);
                counts.push(None);
                extrema.push(*value);
                distinct_payloads.push(None);
            }
            AggregateState::Utf8Min(value) | AggregateState::Utf8Max(value) => {
                kinds.push(if matches!(state, AggregateState::Utf8Min(_)) {
                    STATE_UTF8_MIN
                } else {
                    STATE_UTF8_MAX
                });
                sums.push(None);
                counts.push(None);
                extrema.push(None);
                distinct_payloads.push(
                    value
                        .as_ref()
                        .map(|value| encode_aggregate_value(&AggregateValue::Utf8(value.clone())))
                        .transpose()?,
                );
            }
            AggregateState::StringAgg {
                ordered_values: Some(values),
                ordered_desc: Some(descending),
                delimiter,
                ..
            } => {
                kinds.push(STATE_STRING_AGG_ORDERED);
                sums.push(None);
                counts.push(None);
                extrema.push(None);
                let mut payload = Vec::with_capacity(values.len() + 2);
                payload.push(AggregateValue::Utf8(delimiter.clone()));
                payload.push(AggregateValue::Bool(*descending));
                payload.extend(values.iter().cloned().map(AggregateValue::Utf8));
                distinct_payloads.push(Some(encode_group_keys(&payload)?));
            }
            AggregateState::StringAgg {
                value,
                delimiter,
                ordered_values: None,
                ordered_desc: None,
            } => {
                kinds.push(STATE_STRING_AGG);
                sums.push(None);
                counts.push(None);
                extrema.push(None);
                let payload = [
                    AggregateValue::Utf8(delimiter.clone()),
                    value
                        .clone()
                        .map_or(AggregateValue::Null, AggregateValue::Utf8),
                ];
                distinct_payloads.push(Some(encode_group_keys(&payload)?));
            }
            AggregateState::StringAgg { .. } => {
                return Err(exec_err("invalid ordered STRING_AGG state"));
            }
            AggregateState::ArrayAgg { .. } => {
                return Err(exec_err(
                    "ARRAY_AGG must use the grouped aggregate state codec",
                ));
            }
            AggregateState::Avg { sum, count } => {
                kinds.push(STATE_AVG);
                sums.push(Some(*sum));
                counts.push(Some(*count));
                extrema.push(None);
                distinct_payloads.push(None);
            }
            AggregateState::Moments {
                function,
                count,
                mean,
                m2,
            } => {
                kinds.push(STATE_MOMENTS);
                sums.push(Some(*mean));
                counts.push(Some(*count));
                extrema.push(Some(*m2));
                let encoded = vec![match function {
                    AggFunc::StddevPop => 0,
                    AggFunc::StddevSamp => 1,
                    AggFunc::VariancePop => 2,
                    AggFunc::VarianceSamp => 3,
                    _ => return Err(exec_err("invalid statistical aggregate function")),
                }];
                distinct_payloads.push(Some(encoded));
            }
            AggregateState::MomentsDistinct(state) => {
                kinds.push(STATE_MOMENTS_DISTINCT);
                sums.push(Some(state.mean));
                counts.push(Some(state.count));
                extrema.push(Some(state.m2));
                validate_moment_distinct_values(&state.values, state.count)?;
                let mut encoded = vec![match state.function {
                    AggFunc::StddevPop => 0,
                    AggFunc::StddevSamp => 1,
                    AggFunc::VariancePop => 2,
                    AggFunc::VarianceSamp => 3,
                    _ => return Err(exec_err("invalid statistical aggregate function")),
                }];
                encoded.extend(encode_distinct_values(&state.values)?);
                distinct_payloads.push(Some(encoded));
            }
            AggregateState::CountDistinct(values)
            | AggregateState::IntegerSumDistinct(values)
            | AggregateState::SumDistinct(values)
            | AggregateState::AvgDistinct(values) => {
                let tag = match state {
                    AggregateState::CountDistinct(_) => STATE_COUNT_DISTINCT,
                    AggregateState::IntegerSumDistinct(_) => STATE_INTEGER_SUM_DISTINCT,
                    AggregateState::SumDistinct(_) => STATE_SUM_DISTINCT,
                    AggregateState::AvgDistinct(_) => STATE_AVG_DISTINCT,
                    _ => unreachable!(),
                };
                kinds.push(tag);
                sums.push(None);
                counts.push(None);
                extrema.push(None);
                distinct_payloads.push(Some(encode_distinct_values(values)?));
            }
            AggregateState::ApproxDistinct(_)
            | AggregateState::TrinoHyperLogLog(_)
            | AggregateState::MergeHll(_)
            | AggregateState::ApproxPercentile { .. }
            | AggregateState::DistinctSketch(_)
            | AggregateState::ColumnReadProfile(_) => {
                kinds.push(match state {
                    AggregateState::ApproxDistinct(_) => STATE_APPROX_DISTINCT,
                    AggregateState::TrinoHyperLogLog(_) => STATE_TRINO_HLL,
                    AggregateState::MergeHll(_) => STATE_MERGE_HLL,
                    AggregateState::ApproxPercentile { .. } => STATE_APPROX_PERCENTILE,
                    AggregateState::DistinctSketch(_) => STATE_DISTINCT_SKETCH,
                    _ => STATE_COLUMN_PROFILE,
                });
                sums.push(None);
                counts.push(None);
                extrema.push(None);
                distinct_payloads.push(Some(compact_state::sketch_payload(state)?));
            }
        }
    }

    let distinct_slices = distinct_payloads
        .iter()
        .map(|payload| payload.as_deref())
        .collect::<Vec<_>>();
    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![
            Arc::new(UInt8Array::from(kinds)),
            Arc::new(Float64Array::from(sums)),
            Arc::new(UInt64Array::from(counts)),
            Arc::new(Float64Array::from(extrema)),
            Arc::new(BinaryArray::from(distinct_slices)),
        ],
    )?;
    let mut bytes = Vec::new();
    {
        let mut writer = StreamWriter::try_new(&mut bytes, &schema)?;
        writer.write(&batch)?;
        writer.finish()?;
    }
    Ok(bytes)
}

/// Decodes and validates aggregate accumulators from the versioned Arrow wire format.
pub fn decode_aggregate_states(bytes: &[u8]) -> Result<Vec<AggregateState>> {
    let reader = StreamReader::try_new(Cursor::new(bytes), None)?;
    validate_aggregate_state_schema(&reader.schema())?;
    let mut states = Vec::new();
    for batch in reader {
        let batch = batch?;
        validate_aggregate_state_schema(&batch.schema())?;
        let kinds = batch
            .column(0)
            .as_primitive::<arrow::datatypes::UInt8Type>();
        let sums = batch.column(1).as_primitive::<Float64Type>();
        let counts = batch
            .column(2)
            .as_primitive::<arrow::datatypes::UInt64Type>();
        let extrema = batch.column(3).as_primitive::<Float64Type>();
        let distinct = batch.column(4).as_binary::<i32>();
        for row in 0..batch.num_rows() {
            if kinds.is_null(row) {
                return Err(exec_err("aggregate state kind cannot be null"));
            }
            let state = match kinds.value(row) {
                14 => {
                    if distinct.is_null(row) {
                        return Err(exec_err("missing exact numeric payload"));
                    }
                    let values = decode_group_keys(distinct.value(row))?;
                    let [
                        AggregateValue::Int32(function),
                        AggregateValue::Int32(scale),
                        AggregateValue::Bool(is_distinct),
                        value,
                        tail @ ..,
                    ] = values.as_slice()
                    else {
                        return Err(exec_err("invalid exact numeric payload"));
                    };
                    let function = match function {
                        0 => AggFunc::Sum,
                        1 => AggFunc::Min,
                        2 => AggFunc::Max,
                        3 => AggFunc::Avg,
                        _ => return Err(exec_err("invalid exact function")),
                    };
                    let scale = if *scale == 256 {
                        None
                    } else {
                        Some(i8::try_from(*scale).map_err(|_| exec_err("invalid exact scale"))?)
                    };
                    let value = match value {
                        AggregateValue::Null => None,
                        AggregateValue::Decimal128(n, 0) => Some(*n),
                        _ => return Err(exec_err("invalid exact value")),
                    };
                    if (!*is_distinct && !tail.is_empty())
                        || (*is_distinct
                            && (value.is_some()
                                || !matches!(function, AggFunc::Sum | AggFunc::Avg)))
                    {
                        return Err(exec_err("invalid exact distinct state"));
                    }
                    let mut state = AggregateState::Exact {
                        function,
                        scale,
                        value,
                        distinct: is_distinct.then(DistinctSet::new),
                    };
                    for item in tail {
                        state.update_exact(item.clone())?;
                    }
                    state
                }

                STATE_SUM => AggregateState::Sum {
                    sum: required_f64(sums, row, "sum")?,
                    count: required_u64(counts, row, "sum count")?,
                },
                STATE_NUMBER => {
                    if distinct.is_null(row) {
                        return Err(exec_err("missing NUMBER payload"));
                    }
                    AggregateState::Number(Box::new(NumberTotal::decode(distinct.value(row))?))
                }
                tag @ STATE_INTERVAL..=STATE_INTERVAL_LAST => {
                    if distinct.is_null(row) {
                        return Err(exec_err("missing interval payload"));
                    }
                    AggregateState::Interval(IntervalTotal::decode(tag, distinct.value(row))?)
                }
                STATE_MULTIMAP => {
                    if distinct.is_null(row) {
                        return Err(exec_err("missing multimap state"));
                    }
                    AggregateState::MultimapAgg(MultimapAgg::decode(distinct.value(row))?)
                }
                STATE_MAP_AGG => {
                    if distinct.is_null(row) {
                        return Err(exec_err("missing map_agg state"));
                    }
                    AggregateState::MapAgg(MapAgg::decode(distinct.value(row))?)
                }

                STATE_HISTOGRAM => {
                    if distinct.is_null(row) {
                        return Err(exec_err("missing histogram state"));
                    }
                    AggregateState::Histogram(Histogram::decode(distinct.value(row))?)
                }
                STATE_APPROX_MOST_FREQUENT => {
                    if distinct.is_null(row) {
                        return Err(exec_err("missing approx_most_frequent state"));
                    }
                    AggregateState::ApproxMostFrequent(ApproxMostFrequent::decode(
                        distinct.value(row),
                    )?)
                }
                STATE_MIN_BY | STATE_MAX_BY => {
                    if distinct.is_null(row) {
                        return Err(exec_err("missing keyed extreme"));
                    }
                    AggregateState::Keyed(KeyedExtreme::decode(
                        distinct.value(row),
                        kinds.value(row),
                    )?)
                }
                STATE_CORR..=STATE_KURTOSIS => {
                    if distinct.is_null(row) {
                        return Err(exec_err("missing statistical state"));
                    }
                    AggregateState::Distribution(DistributionState::decode(
                        kinds.value(row),
                        distinct.value(row),
                    )?)
                }
                STATE_SLOPE | STATE_INTERCEPT => {
                    if distinct.is_null(row) {
                        return Err(exec_err("missing regression state"));
                    }
                    AggregateState::Regression(RegressionState::decode(
                        distinct.value(row),
                        kinds.value(row) == STATE_INTERCEPT,
                    )?)
                }
                STATE_COUNT => AggregateState::Count(required_u64(counts, row, "count")?),
                STATE_BOOL_AND | STATE_BOOL_OR => {
                    let value = if distinct.is_null(row) {
                        None
                    } else {
                        let AggregateValue::Bool(value) =
                            decode_aggregate_value(distinct.value(row))?
                        else {
                            return Err(exec_err("invalid boolean aggregate payload"));
                        };
                        Some(value)
                    };
                    if kinds.value(row) == STATE_BOOL_AND {
                        AggregateState::BoolAnd(value)
                    } else {
                        AggregateState::BoolOr(value)
                    }
                }
                STATE_MIN => AggregateState::Min(optional_f64(extrema, row)),
                STATE_MAX => AggregateState::Max(optional_f64(extrema, row)),
                STATE_UTF8_MIN | STATE_UTF8_MAX => {
                    let value = if distinct.is_null(row) {
                        None
                    } else {
                        let AggregateValue::Utf8(value) =
                            decode_aggregate_value(distinct.value(row))?
                        else {
                            return Err(exec_err("invalid UTF-8 extremum payload"));
                        };
                        Some(value)
                    };
                    if kinds.value(row) == STATE_UTF8_MIN {
                        AggregateState::Utf8Min(value)
                    } else {
                        AggregateState::Utf8Max(value)
                    }
                }
                STATE_STRING_AGG => {
                    if distinct.is_null(row) {
                        return Err(exec_err("STRING_AGG state payload cannot be null"));
                    }
                    let values = decode_group_keys(distinct.value(row))?;
                    let [AggregateValue::Utf8(delimiter), value] = values.as_slice() else {
                        return Err(exec_err("invalid STRING_AGG state payload"));
                    };
                    let value = match value {
                        AggregateValue::Null => None,
                        AggregateValue::Utf8(value) => Some(value.clone()),
                        _ => return Err(exec_err("invalid STRING_AGG value payload")),
                    };
                    AggregateState::StringAgg {
                        value,
                        delimiter: delimiter.clone(),
                        ordered_values: None,
                        ordered_desc: None,
                    }
                }
                STATE_STRING_AGG_ORDERED => {
                    if distinct.is_null(row) {
                        return Err(exec_err("ordered STRING_AGG state payload cannot be null"));
                    }
                    let values = decode_group_keys(distinct.value(row))?;
                    let [
                        AggregateValue::Utf8(delimiter),
                        AggregateValue::Bool(descending),
                        items @ ..,
                    ] = values.as_slice()
                    else {
                        return Err(exec_err("invalid ordered STRING_AGG state payload"));
                    };
                    if delimiter.len() > 64 * 1024 || items.len() > MAX_ORDERED_STRING_AGG_VALUES {
                        return Err(exec_err("ordered STRING_AGG state exceeds its bound"));
                    }
                    let mut strings = Vec::with_capacity(items.len());
                    let mut total = 0usize;
                    for item in items {
                        let AggregateValue::Utf8(value) = item else {
                            return Err(exec_err("invalid ordered STRING_AGG value payload"));
                        };
                        total = total
                            .checked_add(value.len())
                            .ok_or_else(|| exec_err("STRING_AGG state size overflow"))?;
                        strings.push(value.clone());
                    }
                    if total > MAX_STRING_AGG_BYTES {
                        return Err(exec_err(
                            "STRING_AGG result exceeds the 16 MiB per-group limit",
                        ));
                    }
                    AggregateState::StringAgg {
                        value: None,
                        delimiter: delimiter.clone(),
                        ordered_values: Some(strings),
                        ordered_desc: Some(*descending),
                    }
                }
                STATE_AVG => AggregateState::Avg {
                    sum: required_f64(sums, row, "average sum")?,
                    count: required_u64(counts, row, "average count")?,
                },
                STATE_MOMENTS | STATE_MOMENTS_DISTINCT => {
                    if distinct.is_null(row)
                        || distinct.value(row).is_empty()
                        || (kinds.value(row) == STATE_MOMENTS && distinct.value(row).len() != 1)
                    {
                        return Err(exec_err("invalid statistical aggregate function payload"));
                    }
                    let function = match distinct.value(row)[0] {
                        0 => AggFunc::StddevPop,
                        1 => AggFunc::StddevSamp,
                        2 => AggFunc::VariancePop,
                        3 => AggFunc::VarianceSamp,
                        _ => return Err(exec_err("invalid statistical aggregate function")),
                    };
                    let count = required_u64(counts, row, "statistical aggregate count")?;
                    let mean = required_f64(sums, row, "statistical aggregate mean")?;
                    let m2 = required_f64(extrema, row, "statistical aggregate M2")?;
                    if kinds.value(row) == STATE_MOMENTS_DISTINCT {
                        let values = decode_distinct_values(&distinct.value(row)[1..])?;
                        validate_moment_distinct_values(&values, count)?;
                        AggregateState::MomentsDistinct(Box::new(MomentsDistinctState {
                            function,
                            count,
                            mean,
                            m2,
                            values,
                        }))
                    } else {
                        AggregateState::Moments {
                            function,
                            count,
                            mean,
                            m2,
                        }
                    }
                }
                STATE_COUNT_DISTINCT => {
                    if distinct.is_null(row) {
                        return Err(exec_err("COUNT DISTINCT state payload cannot be null"));
                    }
                    AggregateState::CountDistinct(decode_distinct_values(distinct.value(row))?)
                }
                STATE_SUM_DISTINCT | STATE_INTEGER_SUM_DISTINCT => {
                    if distinct.is_null(row) {
                        return Err(exec_err("SUM DISTINCT state payload cannot be null"));
                    }
                    let values = decode_distinct_values(distinct.value(row))?;
                    if kinds.value(row) == STATE_INTEGER_SUM_DISTINCT {
                        AggregateState::IntegerSumDistinct(values)
                    } else {
                        AggregateState::SumDistinct(values)
                    }
                }
                STATE_INTEGER_SUM => {
                    if distinct.is_null(row) {
                        return Err(exec_err("integer SUM payload cannot be null"));
                    }
                    let AggregateValue::Decimal128(sum, 0) =
                        decode_aggregate_value(distinct.value(row))?
                    else {
                        return Err(exec_err("invalid integer SUM payload"));
                    };
                    AggregateState::IntegerSum {
                        sum,
                        count: required_u64(counts, row, "count")?,
                    }
                }
                STATE_BITWISE_AND_AGG
                | STATE_BITWISE_OR_AGG
                | STATE_BITWISE_XOR_AGG
                | STATE_INTEGER_MIN
                | STATE_INTEGER_MAX => {
                    let value = if distinct.is_null(row) {
                        None
                    } else {
                        let AggregateValue::Int64(value) =
                            decode_aggregate_value(distinct.value(row))?
                        else {
                            return Err(exec_err("invalid integer extremum payload"));
                        };
                        Some(value)
                    };
                    match kinds.value(row) {
                        STATE_BITWISE_AND_AGG => AggregateState::BitwiseAnd(value),
                        STATE_BITWISE_OR_AGG => AggregateState::BitwiseOr(value),
                        STATE_BITWISE_XOR_AGG => AggregateState::BitwiseXor(value),
                        STATE_INTEGER_MIN => AggregateState::IntegerMin(value),
                        _ => AggregateState::IntegerMax(value),
                    }
                }
                STATE_DECIMAL_SUM => {
                    if distinct.is_null(row) {
                        return Err(exec_err("decimal SUM payload cannot be null"));
                    }
                    let AggregateValue::Decimal128(sum, scale) =
                        decode_aggregate_value(distinct.value(row))?
                    else {
                        return Err(exec_err("invalid decimal SUM payload"));
                    };
                    if !(-38..=38).contains(&scale) {
                        return Err(exec_err("invalid decimal SUM scale"));
                    }
                    AggregateState::DecimalSum {
                        sum,
                        count: required_u64(counts, row, "count")?,
                        scale,
                    }
                }
                STATE_DECIMAL_AVG => {
                    if distinct.is_null(row) {
                        return Err(exec_err("decimal AVG payload cannot be null"));
                    }
                    let AggregateValue::Decimal128(sum, scale) =
                        decode_aggregate_value(distinct.value(row))?
                    else {
                        return Err(exec_err("invalid decimal AVG payload"));
                    };
                    if !(-38..=38).contains(&scale) {
                        return Err(exec_err("invalid decimal AVG scale"));
                    }
                    AggregateState::DecimalAvg {
                        sum,
                        count: required_u64(counts, row, "count")?,
                        scale,
                    }
                }
                STATE_AVG_DISTINCT => {
                    if distinct.is_null(row) {
                        return Err(exec_err("AVG DISTINCT state payload cannot be null"));
                    }
                    AggregateState::AvgDistinct(decode_distinct_values(distinct.value(row))?)
                }
                kind @ (STATE_APPROX_DISTINCT
                | STATE_APPROX_PERCENTILE
                | STATE_DISTINCT_SKETCH
                | STATE_COLUMN_PROFILE) => {
                    if distinct.is_null(row) {
                        return Err(exec_err("sketch state payload cannot be null"));
                    }
                    compact_state::sketch_state(kind, distinct.value(row))?
                }
                kind @ (STATE_TRINO_HLL | STATE_MERGE_HLL) => {
                    if distinct.is_null(row) {
                        return Err(exec_err("sketch state payload cannot be null"));
                    }
                    compact_state::sketch_state(kind, distinct.value(row))?
                }
                kind => return Err(exec_err(format!("unknown aggregate state kind {kind}"))),
            };
            states.push(state);
        }
    }
    Ok(states)
}

fn aggregate_state_schema() -> SchemaRef {
    let metadata = HashMap::from([(
        AGGREGATE_STATE_VERSION_KEY.to_owned(),
        AGGREGATE_STATE_VERSION.to_owned(),
    )]);
    Arc::new(Schema::new_with_metadata(
        vec![
            Field::new("state_kind", DataType::UInt8, false),
            Field::new("sum", DataType::Float64, true),
            Field::new("count", DataType::UInt64, true),
            Field::new("extremum", DataType::Float64, true),
            Field::new("distinct_values", DataType::Binary, true),
        ],
        metadata,
    ))
}

fn validate_aggregate_state_schema(schema: &SchemaRef) -> Result<()> {
    let expected = aggregate_state_schema();
    if schema.fields() != expected.fields()
        || schema
            .metadata()
            .get(AGGREGATE_STATE_VERSION_KEY)
            .map(String::as_str)
            != Some(AGGREGATE_STATE_VERSION)
    {
        return Err(exec_err("incompatible aggregate state Arrow schema"));
    }
    Ok(())
}

fn required_f64(array: &Float64Array, row: usize, field: &str) -> Result<f64> {
    if array.is_null(row) {
        return Err(exec_err(format!("aggregate state {field} cannot be null")));
    }
    Ok(array.value(row))
}

fn required_u64(array: &UInt64Array, row: usize, field: &str) -> Result<u64> {
    if array.is_null(row) {
        return Err(exec_err(format!("aggregate state {field} cannot be null")));
    }
    Ok(array.value(row))
}

fn optional_f64(array: &Float64Array, row: usize) -> Option<f64> {
    (!array.is_null(row)).then(|| array.value(row))
}

fn encode_distinct_values(values: &DistinctSet) -> Result<Vec<u8>> {
    if let Some(first) = values.iter().next() {
        let fixed = match first {
            AggregateValue::UInt64(_) => encode_fixed_integer_distinct_values(
                values,
                VALUE_UINT64,
                8,
                |value| match value {
                    AggregateValue::UInt64(value) => Some(*value),
                    _ => None,
                },
                |value: u64, output| output.extend_from_slice(&value.to_le_bytes()),
            )?,
            AggregateValue::Int64(_) => encode_fixed_integer_distinct_values(
                values,
                VALUE_INT64,
                8,
                |value| match value {
                    AggregateValue::Int64(value) => Some(*value),
                    _ => None,
                },
                |value: i64, output| output.extend_from_slice(&value.to_le_bytes()),
            )?,
            AggregateValue::Int32(_) => encode_fixed_integer_distinct_values(
                values,
                VALUE_INT32,
                4,
                |value| match value {
                    AggregateValue::Int32(value) => Some(*value),
                    _ => None,
                },
                |value: i32, output| output.extend_from_slice(&value.to_le_bytes()),
            )?,
            _ => None,
        };
        if let Some(fixed) = fixed {
            return Ok(fixed);
        }
    }

    let mut encoded = values
        .iter()
        .map(encode_aggregate_value)
        .collect::<Result<Vec<_>>>()?;
    encoded.sort_unstable();
    let mut output = Vec::new();
    write_u64(&mut output, encoded.len())?;
    for value in encoded {
        write_u64(&mut output, value.len())?;
        output.extend_from_slice(&value);
    }
    Ok(output)
}

fn encode_fixed_integer_distinct_values<T: Copy + Ord>(
    values: &DistinctSet,
    tag: u8,
    width: usize,
    mut extract: impl FnMut(&AggregateValue) -> Option<T>,
    mut append: impl FnMut(T, &mut Vec<u8>),
) -> Result<Option<Vec<u8>>> {
    let mut integers = Vec::with_capacity(values.len());
    for value in values {
        let Some(value) = extract(value) else {
            return Ok(None);
        };
        integers.push(value);
    }
    integers.sort_unstable();

    let mut output = Vec::with_capacity(
        DISTINCT_FIXED_MAGIC.len() + 1 + size_of::<u64>() + integers.len() * width,
    );
    output.extend_from_slice(DISTINCT_FIXED_MAGIC);
    output.push(tag);
    write_u64(&mut output, integers.len())?;
    for value in integers {
        append(value, &mut output);
    }
    Ok(Some(output))
}

/// Exact distinct states never carry NULL: SQL COUNT/SUM/AVG DISTINCT ignore
/// NULL before state admission, and the wire decoder rejects it as well.
/// Keep the merge boundary fail-closed if a caller hands it a malformed state
/// assembled outside those paths.
fn validate_distinct_values(values: &DistinctSet) -> Result<()> {
    if values.contains(&AggregateValue::Null) {
        return Err(exec_err("exact distinct state contains NULL"));
    }
    Ok(())
}

fn encode_aggregate_value(value: &AggregateValue) -> Result<Vec<u8>> {
    let mut output = Vec::new();
    encode_aggregate_value_into(value, &mut output)?;
    Ok(output)
}

fn encode_aggregate_value_into(value: &AggregateValue, output: &mut Vec<u8>) -> Result<()> {
    match value {
        AggregateValue::UInt64(value) => {
            output.push(VALUE_UINT64);
            output.extend_from_slice(&value.to_le_bytes());
        }
        AggregateValue::Decimal128(value, scale) => {
            output.push(VALUE_DECIMAL128);
            output.push(*scale as u8);
            output.extend_from_slice(&value.to_le_bytes());
        }
        AggregateValue::Null => return Err(exec_err("null cannot appear in a distinct state")),
        AggregateValue::Bool(value) => {
            output.push(VALUE_BOOL);
            output.push(u8::from(*value));
        }
        AggregateValue::Int32(value) => {
            output.push(VALUE_INT32);
            output.extend_from_slice(&value.to_le_bytes());
        }
        AggregateValue::Int64(value) => {
            output.push(VALUE_INT64);
            output.extend_from_slice(&value.to_le_bytes());
        }
        AggregateValue::Binary(value) => {
            output.push(VALUE_BINARY);
            output.extend_from_slice(value);
        }
        AggregateValue::Utf8(value) => {
            output.push(VALUE_UTF8);
            output.extend_from_slice(value.as_bytes());
        }
        AggregateValue::Float64Bits(value) => {
            output.push(VALUE_FLOAT64_BITS);
            output.extend_from_slice(&value.to_le_bytes());
        }
    }
    Ok(())
}

fn decode_distinct_values(bytes: &[u8]) -> Result<DistinctSet> {
    if bytes.starts_with(DISTINCT_FIXED_MAGIC) {
        return decode_fixed_integer_distinct_values(bytes);
    }

    let mut offset = 0;
    let value_count = read_u64(bytes, &mut offset)?;
    if value_count > (bytes.len().saturating_sub(offset) / 9) as u64 {
        return Err(exec_err("distinct state count exceeds encoded payload"));
    }
    let mut values = DistinctSet::with_capacity(
        usize::try_from(value_count).map_err(|_| exec_err("distinct state is too large"))?,
    );
    for _ in 0..value_count {
        let length = usize::try_from(read_u64(bytes, &mut offset)?)
            .map_err(|_| exec_err("distinct value is too large"))?;
        let end = offset
            .checked_add(length)
            .ok_or_else(|| exec_err("distinct state length overflow"))?;
        let encoded = bytes
            .get(offset..end)
            .ok_or_else(|| exec_err("truncated distinct state payload"))?;
        let value = decode_aggregate_value(encoded)?;
        if matches!(value, AggregateValue::Null) {
            return Err(exec_err("null cannot appear in a distinct state"));
        }
        values.insert(value);
        offset = end;
    }
    if offset != bytes.len() {
        return Err(exec_err("distinct state payload has trailing bytes"));
    }
    Ok(values)
}

fn decode_fixed_integer_distinct_values(bytes: &[u8]) -> Result<DistinctSet> {
    let mut offset = DISTINCT_FIXED_MAGIC.len();
    let tag = *bytes
        .get(offset)
        .ok_or_else(|| exec_err("truncated fixed-width distinct state"))?;
    offset += 1;
    let width = match tag {
        VALUE_INT32 => size_of::<i32>(),
        VALUE_INT64 | VALUE_UINT64 => size_of::<i64>(),
        _ => return Err(exec_err("unsupported fixed-width distinct value type")),
    };
    let count = usize::try_from(read_u64(bytes, &mut offset)?)
        .map_err(|_| exec_err("distinct state is too large"))?;
    let expected_len = count
        .checked_mul(width)
        .and_then(|payload| offset.checked_add(payload))
        .ok_or_else(|| exec_err("distinct state length overflow"))?;
    if expected_len != bytes.len() {
        return Err(exec_err("invalid fixed-width distinct state length"));
    }

    let mut values = DistinctSet::with_capacity(count);
    for chunk in bytes[offset..].chunks_exact(width) {
        let value = match tag {
            VALUE_INT32 => AggregateValue::Int32(i32::from_le_bytes(chunk.try_into().unwrap())),
            VALUE_INT64 => AggregateValue::Int64(i64::from_le_bytes(chunk.try_into().unwrap())),
            VALUE_UINT64 => AggregateValue::UInt64(u64::from_le_bytes(chunk.try_into().unwrap())),
            _ => unreachable!("tag validated before decoding"),
        };
        values.insert(value);
    }
    Ok(values)
}

fn decode_aggregate_value(bytes: &[u8]) -> Result<AggregateValue> {
    let (&tag, payload) = bytes
        .split_first()
        .ok_or_else(|| exec_err("empty distinct value payload"))?;
    match tag {
        VALUE_UINT64 if payload.len() == 8 => Ok(AggregateValue::UInt64(u64::from_le_bytes(
            payload.try_into().unwrap(),
        ))),
        VALUE_DECIMAL128 if payload.len() == 17 => Ok(AggregateValue::Decimal128(
            i128::from_le_bytes(payload[1..].try_into().unwrap()),
            payload[0] as i8,
        )),
        VALUE_NULL if payload.is_empty() => Ok(AggregateValue::Null),
        VALUE_BOOL if payload.len() == 1 && payload[0] <= 1 => {
            Ok(AggregateValue::Bool(payload[0] == 1))
        }
        VALUE_INT32 if payload.len() == size_of::<i32>() => Ok(AggregateValue::Int32(
            i32::from_le_bytes(payload.try_into().expect("validated i32 length")),
        )),
        VALUE_INT64 if payload.len() == size_of::<i64>() => Ok(AggregateValue::Int64(
            i64::from_le_bytes(payload.try_into().expect("validated i64 length")),
        )),
        VALUE_BINARY => Ok(AggregateValue::Binary(payload.to_vec())),
        VALUE_UTF8 => Ok(AggregateValue::Utf8(
            std::str::from_utf8(payload)
                .map_err(|_| exec_err("distinct string is not valid UTF-8"))?
                .to_owned(),
        )),
        VALUE_FLOAT64_BITS if payload.len() == size_of::<u64>() => Ok(AggregateValue::Float64Bits(
            u64::from_le_bytes(payload.try_into().expect("validated f64 bit length")),
        )),
        _ => Err(exec_err("invalid typed distinct value payload")),
    }
}

fn write_u64(output: &mut Vec<u8>, value: usize) -> Result<()> {
    let value = u64::try_from(value).map_err(|_| exec_err("aggregate state is too large"))?;
    output.extend_from_slice(&value.to_le_bytes());
    Ok(())
}

fn read_u64(bytes: &[u8], offset: &mut usize) -> Result<u64> {
    let end = offset
        .checked_add(size_of::<u64>())
        .ok_or_else(|| exec_err("aggregate state offset overflow"))?;
    let encoded = bytes
        .get(*offset..end)
        .ok_or_else(|| exec_err("truncated aggregate state payload"))?;
    *offset = end;
    Ok(u64::from_le_bytes(
        encoded.try_into().expect("validated u64 length"),
    ))
}

type Accumulator = AggregateState;

const HASH_ENTRY_OVERHEAD_BYTES: u64 = 64;
const VECTOR_OVERHEAD_BYTES: u64 = 24;
const DISTINCT_ENTRY_OVERHEAD_BYTES: u64 = 32;

pub struct HashAggregate {
    source: Box<dyn BatchOperator>,
    group_by: Vec<String>,
    aggregates: Vec<AggExpr>,
    output_schema: SchemaRef,
    memory: Option<OperatorMemoryAccount>,
    emitted: bool,
    input_already_reserved: bool,
    preserve_float_sum_input_order: bool,
}

#[derive(Clone, Copy, Default)]
struct DenseCountSumState {
    count: u64,
    sum: i128,
    sum_count: u64,
    occupied: bool,
}

impl HashAggregate {
    fn new_states(&self) -> Vec<AggregateState> {
        self.aggregates
            .iter()
            .enumerate()
            .map(|(i, expression)| {
                AggregateState::new_typed(
                    expression,
                    self.output_schema
                        .field(self.group_by.len() + i)
                        .data_type(),
                )
            })
            .collect()
    }
    pub fn new(
        source: Box<dyn BatchOperator>,
        group_by: Vec<String>,
        aggregates: Vec<AggExpr>,
    ) -> Result<Self> {
        if aggregates.is_empty() {
            return Err(KaveonError::Execution(
                "at least one aggregate expression required".into(),
            ));
        }
        let source_schema = source.schema().clone();
        for col in &group_by {
            source_schema
                .index_of(col)
                .map_err(|_| exec_err(format!("group-by column '{col}' not in input")))?;
            let data_type = source_schema.field_with_name(col)?.data_type();
            if !supported_group_key_type(data_type) {
                return Err(exec_err(format!(
                    "unsupported GROUP BY key type: {data_type}"
                )));
            }
        }
        for agg in &aggregates {
            if let Some(filter_column) = &agg.array_agg_filter {
                if !matches!(agg.func, AggFunc::ArrayAgg) {
                    return Err(exec_err(
                        "ARRAY_AGG FILTER is attached to another aggregate",
                    ));
                }
                let filter_index = source_schema.index_of(filter_column).map_err(|_| {
                    exec_err(format!(
                        "ARRAY_AGG FILTER column '{filter_column}' not in input"
                    ))
                })?;
                if source_schema.field(filter_index).data_type() != &DataType::Boolean {
                    return Err(exec_err(format!(
                        "ARRAY_AGG FILTER column '{filter_column}' must be BOOLEAN"
                    )));
                }
            }
            // DISTINCT does not change an extrema: MIN(DISTINCT x) and
            // MAX(DISTINCT x) have the same result as their non-DISTINCT
            // forms.  Keep the modifier in the logical expression for
            // Trino-compatible parsing, but use the existing extrema state
            // instead of rejecting a valid query at execution validation.
            if agg.needs_distinct_state() && agg.column == "*" {
                return Err(exec_err("COUNT(DISTINCT *) is not supported"));
            }
            if agg.func.is_sketched() {
                validate_approximate(agg, &source_schema)?;
                continue;
            }
            if !matches!(agg.func, AggFunc::Count) {
                let index = source_schema.index_of(&agg.column).map_err(|_| {
                    exec_err(format!("aggregate column '{}' not in input", agg.column))
                })?;
                let data_type = logical_data_type(source_schema.field(index).data_type());
                if matches!(agg.func, AggFunc::StringAgg)
                    && !matches!(
                        data_type,
                        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
                    )
                {
                    return Err(exec_err(format!(
                        "{} requires a text column, got {}",
                        agg.output_name(),
                        source_schema.field(index).data_type()
                    )));
                }
                if matches!(agg.func, AggFunc::BoolAnd | AggFunc::BoolOr)
                    && data_type != &DataType::Boolean
                {
                    return Err(exec_err(format!(
                        "{} requires a boolean column, got {}",
                        agg.output_name(),
                        source_schema.field(index).data_type()
                    )));
                }
                if !matches!(agg.func, AggFunc::StringAgg | AggFunc::ArrayAgg)
                    && !matches!(agg.func, AggFunc::BoolAnd | AggFunc::BoolOr)
                    && !matches!(
                        agg.func,
                        AggFunc::BitwiseAnd | AggFunc::BitwiseOr | AggFunc::BitwiseXor
                    )
                    && !matches!(
                        agg.func,
                        AggFunc::Histogram
                            | AggFunc::ApproxMostFrequent
                            | AggFunc::MapAgg
                            | AggFunc::MapUnion
                            | AggFunc::MultimapAgg
                            | AggFunc::MinBy
                            | AggFunc::MaxBy
                            | AggFunc::Corr
                            | AggFunc::CovarPop
                            | AggFunc::CovarSamp
                            | AggFunc::RegrSlope
                            | AggFunc::RegrIntercept
                    )
                    && !is_numeric_type(data_type)
                    && !(matches!(agg.func, AggFunc::Sum | AggFunc::Avg)
                        && (interval_type(data_type) || is_number(data_type)))
                    && !(matches!(agg.func, AggFunc::Min | AggFunc::Max)
                        && matches!(
                            data_type,
                            DataType::Utf8
                                | DataType::LargeUtf8
                                | DataType::Utf8View
                                | DataType::Date32
                                | DataType::Timestamp(_, _)
                        ))
                {
                    return Err(exec_err(format!(
                        "{} requires a numeric column, got {}",
                        agg.output_name(),
                        source_schema.field(index).data_type()
                    )));
                }
            } else if agg.column != "*" {
                source_schema.index_of(&agg.column).map_err(|_| {
                    exec_err(format!("aggregate column '{}' not in input", agg.column))
                })?;
            }
        }

        let mut fields: Vec<Field> = group_by
            .iter()
            .map(|col| {
                let f = source_schema.field_with_name(col).unwrap();
                Field::new(
                    f.name(),
                    execution_data_type(f.data_type()),
                    f.is_nullable(),
                )
            })
            .collect();
        for (agg, data_type) in aggregates
            .iter()
            .zip(aggregate_output_types(&aggregates, &source_schema)?)
        {
            fields.push(Field::new(agg.output_name(), data_type, true));
        }
        let output_schema = Arc::new(Schema::new(fields));

        Ok(Self {
            source,
            group_by,
            aggregates,
            output_schema,
            memory: None,
            emitted: false,
            input_already_reserved: false,
            preserve_float_sum_input_order: false,
        })
    }

    pub fn new_with_memory(
        source: Box<dyn BatchOperator>,
        group_by: Vec<String>,
        aggregates: Vec<AggExpr>,
        memory: OperatorMemoryAccount,
    ) -> Result<Self> {
        let mut operator = Self::new(source, group_by, aggregates)?;
        operator.memory = Some(memory);
        Ok(operator)
    }

    /// Accumulate floating SUM/AVG values in input order instead of reducing
    /// each batch to a subtotal. Used where matching a reference engine's
    /// floating-point reduction order is part of the result contract.
    pub fn with_preserved_float_sum_input_order(mut self) -> Self {
        self.preserve_float_sum_input_order = true;
        self
    }

    /// The source must retain a query reservation covering every yielded buffer
    /// until its next next_batch call. Intended for guarded local worker channels.
    pub(crate) fn with_reserved_input(mut self) -> Self {
        self.input_already_reserved = true;
        self
    }

    /// Consumes the input and returns mergeable per-group accumulator state.
    pub fn into_grouped_states(self) -> Result<Vec<GroupedAggregateState>> {
        self.into_grouped_states_with_reservations()
            .map(|(groups, _)| groups)
    }

    /// Keeps accumulator reservations alive across partial-state serialization.
    /// Callers retaining the states must retain the returned reservations too.
    pub fn into_grouped_states_with_reservations(
        mut self,
    ) -> Result<(Vec<GroupedAggregateState>, Vec<MemoryReservation>)> {
        let (groups, reservations) = self.collect_states()?;
        if groups.is_empty() && !self.group_by.is_empty() {
            return Ok((Vec::new(), reservations));
        }
        let groups = if groups.is_empty() {
            vec![(Vec::new(), self.new_states())]
        } else {
            groups.into_iter().collect()
        };
        Ok((
            groups
                .into_iter()
                .map(|(keys, states)| GroupedAggregateState {
                    group_keys: keys.into_iter().map(AggregateValue::from).collect(),
                    states,
                })
                .collect(),
            reservations,
        ))
    }

    /// The finished aggregates' output types, from the source schema.
    pub fn output_types(&self) -> Result<Vec<DataType>> {
        aggregate_output_types(&self.aggregates, self.source.schema())
    }

    /// The group keys' types as the exchange carries them.
    pub fn exchanged_key_types(&self) -> Result<Vec<DataType>> {
        columnar_aggregate::exchanged_key_types(self.source.schema(), &self.group_by)
    }

    /// The partial stage's output — the grouped-state batch — with the
    /// memory it holds. Columnar for every shape the columnar aggregate
    /// carries, so the groups go from the columns to the wire without a row
    /// representation; the row paths otherwise.
    pub fn into_partial_batch(
        mut self,
        group_types: &[DataType],
        output_types: &[DataType],
    ) -> Result<(RecordBatch, Vec<MemoryReservation>)> {
        let memory = self.memory.clone();
        if let Some(key_types) = self.columnar_key_types() {
            let (groups, mut reservations) = self.collect_columnar(key_types)?;
            if let Some(memory) = &memory {
                // The columns know their encoded size; the builders are
                // sized from it, with room for the estimate to be short.
                reservations.push(memory.reserve(groups.encoded_bytes() * 3 / 2)?);
            }
            let batch = columnar_partial_batch(&groups, group_types, output_types)?;
            return Ok((batch, reservations));
        }
        let (states, mut reservations) = self.into_grouped_states_with_reservations()?;
        if let Some(memory) = &memory {
            reservations.push(memory.reserve(partial_encoding_bytes(&reservations, states.len()))?);
        }
        let batch = grouped_aggregate_states_to_schema_batch(&states, group_types, output_types)?;
        Ok((batch, reservations))
    }

    /// The pass-through encoder for this operator's shape, over the same
    /// source schema; the operator's source is dropped unread.
    pub fn into_partial_batch_encoder(self) -> Result<PartialBatchEncoder> {
        let input_schema = Arc::clone(self.source.schema());
        let group_types = self.exchanged_key_types()?;
        let output_types = self.output_types()?;
        let key_indices = self
            .group_by
            .iter()
            .map(|name| input_schema.index_of(name).expect("validated group key"))
            .collect::<Vec<_>>();
        let value_indices = self
            .aggregates
            .iter()
            .map(|aggregate| {
                (aggregate.column != "*")
                    .then(|| input_schema.index_of(&aggregate.column))
                    .transpose()
                    .expect("validated aggregate input")
            })
            .collect::<Vec<_>>();
        let groups = self
            .columnar_key_types()
            .and_then(|key_types| ColumnarGroups::new(&key_types, &self.new_states()));
        Ok(PartialBatchEncoder {
            group_by: self.group_by,
            aggregates: self.aggregates,
            input_schema,
            key_indices,
            value_indices,
            groups,
            group_types,
            output_types,
            memory: self.memory,
            table_memory: ReservationSlab::default(),
        })
    }

    /// The key types the columnar aggregate takes for this shape, or None
    /// when it stays on the row paths: every key carried, at least one key
    /// not dictionary-encoded (the coded fold wins for the low-cardinality
    /// columns dictionaries carry) unless a text extreme needs the values,
    /// and every aggregate one the columns update in place.
    fn columnar_key_types(&self) -> Option<Vec<DataType>> {
        if self.preserve_float_sum_input_order
            && self.aggregates.iter().any(|aggregate| {
                matches!(aggregate.func, AggFunc::Sum | AggFunc::Avg)
                    && aggregate.column != "*"
                    && self
                        .source
                        .schema()
                        .field_with_name(&aggregate.column)
                        .is_ok_and(|field| field.data_type() == &DataType::Float64)
            })
        {
            return None;
        }
        if self.group_by.is_empty() || self.group_by.len() > columnar_aggregate::MAX_KEYS {
            return None;
        }
        let schema = self.source.schema();
        let mut key_types = Vec::with_capacity(self.group_by.len());
        for name in &self.group_by {
            let data_type = schema.field_with_name(name).ok()?.data_type();
            if !columnar_aggregate::supports_key(data_type) {
                return None;
            }
            key_types.push(data_type.clone());
        }
        let template = self.new_states();
        let text_extremes = template.iter().any(|state| {
            matches!(
                state,
                AggregateState::Utf8Min(_) | AggregateState::Utf8Max(_)
            )
        });
        if !text_extremes
            && key_types
                .iter()
                .all(|data_type| matches!(data_type, DataType::Dictionary(_, _)))
        {
            return None;
        }
        for (aggregate, state) in self.aggregates.iter().zip(&template) {
            let input = if aggregate.column == "*" {
                None
            } else {
                Some(schema.field_with_name(&aggregate.column).ok()?.data_type())
            };
            if !columnar_aggregate::supports_aggregate(aggregate, input, state) {
                return None;
            }
        }
        Some(key_types)
    }

    /// Drains the source through the columnar aggregate. Each batch's worst
    /// case — every row a new group, plus its text bytes and any index
    /// doubling — is ensured before the batch is applied, and what it
    /// actually took is charged after.
    fn collect_columnar(
        &mut self,
        key_types: Vec<DataType>,
    ) -> Result<(ColumnarGroups, Vec<MemoryReservation>)> {
        let template = self.new_states();
        let mut groups = ColumnarGroups::new(&key_types, &template)
            .ok_or_else(|| exec_err("columnar aggregate rejected a carried shape"))?;
        let mut reservations = ReservationSlab::default();
        let metrics = self
            .memory
            .as_ref()
            .map(|memory| aggregate_metrics(memory.query()))
            .transpose()?;
        let schema = self.source.schema();
        let key_indices = self
            .group_by
            .iter()
            .map(|name| schema.index_of(name).expect("validated group key"))
            .collect::<Vec<_>>();
        let value_indices = self
            .aggregates
            .iter()
            .map(|aggregate| {
                (aggregate.column != "*")
                    .then(|| schema.index_of(&aggregate.column))
                    .transpose()
                    .expect("validated aggregate input")
            })
            .collect::<Vec<_>>();
        let slot_bytes = groups.slot_bytes();
        // The table's next doubling, reserved before it happens and replaced
        // at the next: the old table is freed once the copy is done, so
        // only one doubling is ever outstanding.
        let mut growth: Option<MemoryReservation> = None;
        let mut growth_reserved_at = 0usize;

        while let Some(batch) = self.source.next_batch()? {
            let rows = batch.num_rows();
            if let Some(metrics) = &metrics {
                metrics.input_rows.fetch_add(rows as u64, Ordering::Relaxed);
            }
            let _input_memory = if self.input_already_reserved {
                None
            } else {
                self.memory
                    .as_ref()
                    .map(|account| account.reserve(batch.get_array_memory_size() as u64))
                    .transpose()?
            };
            let keys = key_indices
                .iter()
                .map(|index| batch.column(*index).clone())
                .collect::<Vec<_>>();
            let values = value_indices
                .iter()
                .map(|index| {
                    index
                        .map(|index| day_numbers(batch.column(index)))
                        .transpose()
                })
                .collect::<Result<Vec<_>>>()?;
            let values = values.iter().map(Option::as_ref).collect::<Vec<_>>();
            if let Some(memory) = &self.memory {
                memory.check_cancelled()?;
                let doubling = groups.growth_bytes(rows);
                if doubling != 0 && groups.capacity() != growth_reserved_at {
                    // Release the previous doubling before taking this one.
                    drop(growth.take());
                    growth = Some(memory.reserve(doubling)?);
                    growth_reserved_at = groups.capacity();
                }
                let key_bytes = keys
                    .iter()
                    .map(|array| array.get_array_memory_size() as u64)
                    .sum::<u64>();
                reservations.ensure(
                    memory,
                    (rows as u64)
                        .saturating_mul(slot_bytes)
                        .saturating_add(groups.auxiliary_bytes())
                        .saturating_add(groups.scratch_bytes(rows))
                        .saturating_add(key_bytes),
                )?;
            }
            let (created, new_bytes) = groups.push_batch(&keys, &values, rows)?;
            if let Some(memory) = &self.memory {
                reservations.reserve(
                    memory,
                    (created as u64)
                        .saturating_mul(slot_bytes)
                        .saturating_add(new_bytes),
                )?;
            }
            if let Some(metrics) = &metrics {
                metrics
                    .groups_created
                    .fetch_add(created as u64, Ordering::Relaxed);
            }
        }
        let mut guards = reservations.into_guards();
        guards.extend(growth);
        Ok((groups, guards))
    }

    fn collect_states(&mut self) -> Result<(GroupStateMap, Vec<MemoryReservation>)> {
        if self.group_by.len() == 1
            && self.aggregates.len() == 2
            && matches!(self.aggregates[0].func, AggFunc::Count)
            && self.aggregates[0].column == "*"
            && !self.aggregates[0].distinct
            && matches!(self.aggregates[1].func, AggFunc::Sum)
            && !self.aggregates[1].distinct
            && self
                .source
                .schema()
                .field_with_name(&self.group_by[0])?
                .data_type()
                == &DataType::Int64
            && self
                .source
                .schema()
                .field_with_name(&self.aggregates[1].column)?
                .data_type()
                == &DataType::Int64
        {
            return self.collect_dense_i64_count_sum_states();
        }
        if self.group_by.len() == 1
            && self.aggregates.len() == 2
            && matches!(self.aggregates[0].func, AggFunc::Count)
            && self.aggregates[0].column == "*"
            && !self.aggregates[0].distinct
            && matches!(self.aggregates[1].func, AggFunc::Sum)
            && !self.aggregates[1].distinct
            && is_string_key_type(
                self.source
                    .schema()
                    .field_with_name(&self.group_by[0])?
                    .data_type(),
            )
        {
            let schema = self.source.schema();
            match schema
                .field_with_name(&self.aggregates[1].column)?
                .data_type()
            {
                DataType::Int64 => {
                    return self.collect_coded_string_count_sum_states::<Int64Type>(None);
                }
                // A batch of up to 19-digit terms fits in i128. Wider
                // decimals retain per-row overflow checks in input order.
                DataType::Decimal128(1..=19, scale) => {
                    return self
                        .collect_coded_string_count_sum_states::<arrow::datatypes::Decimal128Type>(
                            Some(*scale),
                        );
                }
                _ => {}
            }
        }
        if let Some(key_types) = self.columnar_key_types() {
            let (groups, mut reservations) = self.collect_columnar(key_types)?;
            if let Some(memory) = &self.memory {
                // The row representation the local consumer takes: two small
                // vectors per group.
                reservations.push(memory.reserve((groups.len() as u64).saturating_mul(160))?);
            }
            return Ok((groups.into_groups(), reservations));
        }
        // Group keys are query-local and do not need the standard library's
        // comparatively expensive SipHash. AHash retains per-map randomized
        // seeds while materially reducing the hot-path cost of large GROUP BYs.
        let mut groups: AHashMap<InlineGroupKey, Vec<Accumulator>> = AHashMap::new();
        let mut reservations = ReservationSlab::default();
        let mut sketch_text = String::new();
        // Every state a batch can be folded into with one call per group.
        let has_float_sum_or_avg = self.preserve_float_sum_input_order
            && self.aggregates.iter().any(|aggregate| {
                matches!(aggregate.func, AggFunc::Sum | AggFunc::Avg)
                    && aggregate.column != "*"
                    && self
                        .source
                        .schema()
                        .field_with_name(&aggregate.column)
                        .is_ok_and(|field| field.data_type() == &DataType::Float64)
            });
        let vectorisable_states = !has_float_sum_or_avg
            && self.new_states().iter().all(|state| {
                matches!(
                    state,
                    AggregateState::Count(_)
                        | AggregateState::CountDistinct(_)
                        | AggregateState::IntegerSum { .. }
                        | AggregateState::IntegerMin(_)
                        | AggregateState::IntegerMax(_)
                        | AggregateState::Sum { .. }
                        | AggregateState::Avg { .. }
                        | AggregateState::Min(_)
                        | AggregateState::Max(_)
                )
            });
        let metrics = self
            .memory
            .as_ref()
            .map(|memory| aggregate_metrics(memory.query()))
            .transpose()?;
        while let Some(batch) = self.source.next_batch()? {
            if let Some(metrics) = &metrics {
                metrics
                    .input_rows
                    .fetch_add(batch.num_rows() as u64, Ordering::Relaxed);
            }
            let _input_memory = if self.input_already_reserved {
                None
            } else {
                self.memory
                    .as_ref()
                    .map(|account| account.reserve(batch.get_array_memory_size() as u64))
                    .transpose()?
            };
            let schema = batch.schema();
            let group_arrays = self
                .group_by
                .iter()
                .map(|column| batch.column(schema.index_of(column).unwrap()))
                .collect::<Vec<_>>();
            let aggregate_arrays = self
                .aggregates
                .iter()
                .map(|aggregate| {
                    (!(matches!(aggregate.func, AggFunc::Count) && aggregate.column == "*"))
                        .then(|| {
                            let array = batch.column(schema.index_of(&aggregate.column).unwrap());
                            if aggregate.func.is_sketched() {
                                sketch_input(array)
                            } else {
                                day_numbers(array)
                            }
                        })
                        .transpose()
                })
                .collect::<Result<Vec<_>>>()?;
            let aggregate_arrays = aggregate_arrays
                .iter()
                .map(Option::as_ref)
                .collect::<Vec<_>>();
            let aggregate_order_arrays = self
                .aggregates
                .iter()
                .map(|aggregate| {
                    aggregate.array_agg_order_by.as_ref().map(|order_keys| {
                        order_keys
                            .iter()
                            .map(|(column, _, _)| batch.column(schema.index_of(column).unwrap()))
                            .collect::<Vec<_>>()
                    })
                })
                .collect::<Vec<_>>();
            let aggregate_filter_arrays = self
                .aggregates
                .iter()
                .map(|aggregate| {
                    aggregate
                        .array_agg_filter
                        .as_ref()
                        .map(|column| batch.column(schema.index_of(column).unwrap()))
                })
                .collect::<Vec<_>>();
            let count_sum_i64 = (self.aggregates.len() == 2
                && matches!(self.aggregates[0].func, AggFunc::Count)
                && self.aggregates[0].column == "*"
                && !self.aggregates[0].distinct
                && matches!(self.aggregates[1].func, AggFunc::Sum)
                && !self.aggregates[1].distinct)
                .then(|| aggregate_arrays[1])
                .flatten()
                .filter(|array| array.data_type() == &DataType::Int64)
                .map(|array| array.as_primitive::<Int64Type>());
            if self.group_by.is_empty() {
                if groups.is_empty()
                    && let Some(memory) = &self.memory
                {
                    reservations
                        .reserve(memory, estimated_group_bytes(&[], self.aggregates.len()))?;
                }
                if groups.is_empty()
                    && let Some(metrics) = &metrics
                {
                    metrics.groups_created.fetch_add(1, Ordering::Relaxed);
                }
                let states = groups
                    .entry(InlineGroupKey::Empty)
                    .or_insert_with(|| self.new_states());
                for (index, aggregate) in self.aggregates.iter().enumerate() {
                    let state = &mut states[index];
                    if let AggregateState::Count(count) = state {
                        let count_batch = aggregate_arrays[index]
                            .map_or(batch.num_rows(), |a| a.len() - a.null_count());
                        *count = count
                            .checked_add(count_batch as u64)
                            .ok_or_else(|| exec_err("COUNT overflow"))?;
                        continue;
                    }
                    let array =
                        aggregate_arrays[index].expect("non-count aggregate requires input");
                    if matches!(state, AggregateState::ArrayAgg { .. }) {
                        for row in 0..batch.num_rows() {
                            if let Some(filter) = aggregate_filter_arrays[index]
                                && (filter.is_null(row) || !filter.as_boolean().value(row))
                            {
                                continue;
                            }
                            if row % 1024 == 0
                                && let Some(memory) = &self.memory
                            {
                                memory.check_cancelled()?;
                            }
                            let value: AggregateValue = extract_key(array, row).into();
                            let order_keys = aggregate_order_arrays[index]
                                .as_ref()
                                .into_iter()
                                .flatten()
                                .map(|key| extract_key(key, row).into())
                                .collect::<Vec<AggregateValue>>();
                            let growth = state.array_agg_update_growth(&value, &order_keys)?;
                            if let Some(memory) = &self.memory {
                                reservations.reserve(memory, growth)?;
                            }
                            let admitted = state.update_array_agg(value, order_keys)?;
                            debug_assert_eq!(admitted, growth);
                        }
                        continue;
                    }
                    if state.is_sketch() {
                        let before = state.sketch_bytes();
                        state.fold_sketch(array)?;
                        charge_sketch_growth(
                            state,
                            before,
                            self.memory.as_ref(),
                            &mut reservations,
                        )?;
                        continue;
                    }
                    let preserve_rowwise_float_sum = self.preserve_float_sum_input_order
                        && matches!(
                            state,
                            AggregateState::Sum { .. } | AggregateState::Avg { .. }
                        )
                        && array.data_type() == &DataType::Float64;
                    if !aggregate.needs_distinct_state()
                        && !preserve_rowwise_float_sum
                        && fold_batch_into(state, array)?
                    {
                        continue;
                    }
                    if aggregate.needs_distinct_state()
                        && let Some(dictionary) = int32_dictionary(array)
                    {
                        // The batch's distinct values are its used dictionary
                        // entries: one pass over the keys, one admission per
                        // value instead of one per row.
                        let values = dictionary.values();
                        for index in used_dictionary_indices(dictionary) {
                            if values.is_null(index) {
                                continue;
                            }
                            let value: AggregateValue = extract_key(values, index).into();
                            let admitted = admit_distinct_value(
                                state,
                                value,
                                self.memory.as_ref(),
                                &mut reservations,
                            )?;
                            if admitted && let Some(metrics) = &metrics {
                                metrics
                                    .distinct_values_admitted
                                    .fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        continue;
                    }
                    for row in 0..batch.num_rows() {
                        if row % 1024 == 0
                            && let Some(memory) = &self.memory
                        {
                            memory.check_cancelled()?;
                        }
                        if array.is_null(row) {
                            continue;
                        }
                        if aggregate.needs_distinct_state() {
                            let value: AggregateValue = extract_key(array, row).into();
                            let admitted = admit_distinct_value(
                                state,
                                value,
                                self.memory.as_ref(),
                                &mut reservations,
                            )?;
                            if admitted && let Some(metrics) = &metrics {
                                metrics
                                    .distinct_values_admitted
                                    .fetch_add(1, Ordering::Relaxed);
                            }
                        } else if let AggregateState::Number(t) = &mut *state {
                            t.add_row(array, row)?;
                        } else if let AggregateState::Interval(t) = &mut *state {
                            t.add_row(array, row)?;
                        } else if let AggregateState::MultimapAgg(m) = &mut *state {
                            m.add_row(array, row, self.memory.as_ref(), &mut reservations)?;
                        } else if let AggregateState::MapAgg(m) = &mut *state {
                            m.add_row(array, row, self.memory.as_ref(), &mut reservations)?;
                        } else if let AggregateState::Histogram(h) = &mut *state {
                            h.add(
                                extract_key(array, row).into(),
                                1,
                                self.memory.as_ref(),
                                &mut reservations,
                            )?;
                        } else if let AggregateState::ApproxMostFrequent(h) = &mut *state {
                            h.offer(
                                approx_most_frequent_key(array, row),
                                1,
                                self.memory.as_ref(),
                                &mut reservations,
                            )?;
                        } else if let AggregateState::Keyed(k) = &mut *state {
                            k.add_row(array, row, self.memory.as_ref(), &mut reservations)?;
                        } else if let AggregateState::Distribution(stats) = &mut *state {
                            stats.add_row(array, row)?;
                        } else if let AggregateState::Regression(summary) = &mut *state {
                            summary.add_row(array, row)?;
                        } else if matches!(
                            state,
                            AggregateState::BoolAnd(_) | AggregateState::BoolOr(_)
                        ) {
                            state.update_boolean(array.as_boolean().value(row))?;
                        } else if matches!(state, AggregateState::Exact { .. }) {
                            state.update_exact(extract_key(array, row).into())?;
                        } else if matches!(
                            state,
                            AggregateState::Utf8Min(_)
                                | AggregateState::Utf8Max(_)
                                | AggregateState::StringAgg { .. }
                        ) {
                            let value = extract_utf8_value(array, row)?;
                            state.update_utf8(&value)?;
                        } else if matches!(
                            state,
                            AggregateState::DecimalSum { .. } | AggregateState::DecimalAvg { .. }
                        ) {
                            state.update_decimal(
                                array
                                    .as_primitive::<arrow::datatypes::Decimal128Type>()
                                    .value(row),
                            )?;
                        } else if matches!(
                            state,
                            AggregateState::IntegerSum { .. }
                                | AggregateState::IntegerMin(_)
                                | AggregateState::IntegerMax(_)
                                | AggregateState::BitwiseAnd(_)
                                | AggregateState::BitwiseOr(_)
                                | AggregateState::BitwiseXor(_)
                        ) {
                            let value = if array.data_type() == &DataType::Int8 {
                                array
                                    .as_primitive::<arrow::datatypes::Int8Type>()
                                    .value(row) as i64
                            } else if array.data_type() == &DataType::Int16 {
                                array
                                    .as_primitive::<arrow::datatypes::Int16Type>()
                                    .value(row) as i64
                            } else if array.data_type() == &DataType::Int32 {
                                array.as_primitive::<Int32Type>().value(row) as i64
                            } else {
                                array.as_primitive::<Int64Type>().value(row)
                            };
                            state.update_integer(value)?;
                        } else {
                            state.update_numeric(extract_f64(array, row)?)?;
                        }
                    }
                }
                continue;
            }
            let prepared = group_arrays
                .iter()
                .map(|array| prepare_keys(array))
                .collect::<Vec<_>>();
            // One coded string key: resolve every distinct value of the batch
            // to its group state once, up front, then index rows by code.
            // No hash, no key clone and no map access per row. The pointers
            // stay valid because the map is not touched again until the batch
            // is done — every insert this batch needs happens here.
            let mut slots: Vec<*mut Vec<Accumulator>> = Vec::new();
            let mut null_slot: *mut Vec<Accumulator> = std::ptr::null_mut();
            let combined_codes: Vec<u32>;
            let coded_codes: Option<&[u32]> = match prepared.as_slice() {
                [PreparedKeys::Coded { codes, table }] => {
                    // A dictionary's table lists every value the column can
                    // hold; only the values this batch actually carries may
                    // become groups (a filtered batch must not invent empty ones).
                    let mut present = vec![false; table.len()];
                    for code in codes {
                        if *code != NULL_CODE {
                            present[*code as usize] = true;
                        }
                    }
                    for key in table
                        .iter()
                        .enumerate()
                        .filter(|(index, _)| present[*index])
                        .map(|(_, key)| key)
                        .chain(codes.contains(&NULL_CODE).then_some(&GroupKey::Null))
                    {
                        let inline = InlineGroupKey::Single(key.clone());
                        if let Entry::Vacant(entry) = groups.entry(inline) {
                            if let Some(memory) = &self.memory {
                                reservations.reserve(
                                    memory,
                                    estimated_group_bytes(
                                        entry.key().as_slice(),
                                        self.aggregates.len(),
                                    ),
                                )?;
                            }
                            if let Some(metrics) = &metrics {
                                metrics.groups_created.fetch_add(1, Ordering::Relaxed);
                            }
                            entry.insert(self.new_states());
                        }
                    }
                    slots = table
                        .iter()
                        .enumerate()
                        .map(|(index, key)| {
                            if !present[index] {
                                return std::ptr::null_mut();
                            }
                            groups
                                .get_mut(&InlineGroupKey::Single(key.clone()))
                                .map_or(std::ptr::null_mut(), |states| states as *mut _)
                        })
                        .collect();
                    if codes.contains(&NULL_CODE) {
                        null_slot = groups
                            .get_mut(&InlineGroupKey::Single(GroupKey::Null))
                            .map_or(std::ptr::null_mut(), |states| states as *mut _);
                    }
                    Some(codes.as_slice())
                }
                // Several coded keys: one combined code per row (mixed radix
                // over each key's table plus a null slot), bounded so the
                // per-batch vectors stay small. "by country and industry" is
                // 27 × 13 cells.
                keys if keys.len() >= 2
                    && keys
                        .iter()
                        .all(|key| matches!(key, PreparedKeys::Coded { .. }))
                    && keys
                        .iter()
                        .map(|key| match key {
                            PreparedKeys::Coded { table, .. } => table.len() + 1,
                            PreparedKeys::Direct(_) => 1,
                        })
                        .try_fold(1_usize, |cells, size| cells.checked_mul(size))
                        .is_some_and(|cells| cells <= MAX_COMBINED_CELLS) =>
                {
                    let parts: Vec<(&[u32], &[GroupKey])> = keys
                        .iter()
                        .map(|key| match key {
                            PreparedKeys::Coded { codes, table } => {
                                (codes.as_slice(), table.as_slice())
                            }
                            PreparedKeys::Direct(_) => unreachable!("checked above"),
                        })
                        .collect();
                    let sizes: Vec<usize> =
                        parts.iter().map(|(_, table)| table.len() + 1).collect();
                    let cells: usize = sizes.iter().product();
                    combined_codes = (0..batch.num_rows())
                        .map(|row| {
                            parts.iter().zip(&sizes).fold(
                                0_usize,
                                |combined, ((codes, table), size)| {
                                    let index = match codes[row] {
                                        NULL_CODE => table.len(),
                                        code => code as usize,
                                    };
                                    combined * size + index
                                },
                            ) as u32
                        })
                        .collect();
                    let mut seen = vec![false; cells];
                    for code in &combined_codes {
                        seen[*code as usize] = true;
                    }
                    let key_of = |mut cell: usize| -> InlineGroupKey {
                        let mut parts_keys = vec![GroupKey::Null; parts.len()];
                        for (position, ((_, table), size)) in
                            parts.iter().zip(&sizes).enumerate().rev()
                        {
                            let index = cell % size;
                            cell /= size;
                            parts_keys[position] = if index == table.len() {
                                GroupKey::Null
                            } else {
                                table[index].clone()
                            };
                        }
                        InlineGroupKey::Multiple(parts_keys)
                    };
                    for cell in (0..cells).filter(|cell| seen[*cell]) {
                        if let Entry::Vacant(entry) = groups.entry(key_of(cell)) {
                            if let Some(memory) = &self.memory {
                                reservations.reserve(
                                    memory,
                                    estimated_group_bytes(
                                        entry.key().as_slice(),
                                        self.aggregates.len(),
                                    ),
                                )?;
                            }
                            if let Some(metrics) = &metrics {
                                metrics.groups_created.fetch_add(1, Ordering::Relaxed);
                            }
                            entry.insert(self.new_states());
                        }
                    }
                    slots = (0..cells)
                        .map(|cell| {
                            if !seen[cell] {
                                return std::ptr::null_mut();
                            }
                            groups
                                .get_mut(&key_of(cell))
                                .map_or(std::ptr::null_mut(), |states| states as *mut _)
                        })
                        .collect();
                    Some(combined_codes.as_slice())
                }
                _ => None,
            };
            if let Some(codes) = coded_codes
                && vectorisable_states
                && self
                    .aggregates
                    .iter()
                    .enumerate()
                    .all(|(index, aggregate)| {
                        if aggregate.needs_distinct_state() {
                            // COUNT(DISTINCT dictionary column): distinct pairs
                            // of (group, value) per batch through a bitset.
                            matches!(aggregate.func, AggFunc::Count)
                                && aggregate_arrays[index].is_some_and(|array| {
                                    int32_dictionary(array).is_some_and(|dictionary| {
                                        (dictionary.values().len() + 1)
                                            .checked_mul(slots.len() + 1)
                                            .is_some_and(|pairs| pairs <= MAX_COMBINED_CELLS)
                                    })
                                })
                        } else {
                            aggregate_arrays[index].is_none_or(foldable)
                        }
                    })
            {
                if let Some(memory) = &self.memory {
                    memory.check_cancelled()?;
                }
                let cells = slots.len() + 1; // the last cell is the null key
                let null_cell = slots.len();
                let cell_of = |code: u32| {
                    if code == NULL_CODE {
                        null_cell
                    } else {
                        code as usize
                    }
                };
                for (index, aggregate) in self.aggregates.iter().enumerate() {
                    let mut counts = vec![0_u64; cells];
                    match aggregate_arrays[index] {
                        None => {
                            for code in codes {
                                counts[cell_of(*code)] += 1;
                            }
                            for (cell, count) in
                                counts.into_iter().enumerate().filter(|(_, n)| *n > 0)
                            {
                                let slot = if cell == null_cell {
                                    null_slot
                                } else {
                                    slots[cell]
                                };
                                // SAFETY: see the row loop below; the map is untouched here.
                                let states = unsafe { &mut *slot };
                                if let AggregateState::Count(total) = &mut states[index] {
                                    *total = total
                                        .checked_add(count)
                                        .ok_or_else(|| exec_err("COUNT overflow"))?;
                                }
                            }
                        }
                        Some(array) if aggregate.needs_distinct_state() => {
                            let dictionary =
                                int32_dictionary(array).expect("checked before this path");
                            let values = dictionary.values();
                            let width = values.len();
                            let mut seen = vec![false; cells * width];
                            let keys = dictionary.keys();
                            for (row, code) in codes.iter().enumerate() {
                                if keys.is_valid(row) {
                                    seen[cell_of(*code) * width + keys.value(row) as usize] = true;
                                }
                            }
                            for (pair, _) in seen.iter().enumerate().filter(|(_, seen)| **seen) {
                                let (cell, value_index) = (pair / width, pair % width);
                                if values.is_null(value_index) {
                                    continue;
                                }
                                let slot = if cell == null_cell {
                                    null_slot
                                } else {
                                    slots[cell]
                                };
                                let states = unsafe { &mut *slot };
                                let value: AggregateValue = extract_key(values, value_index).into();
                                let admitted = admit_distinct_value(
                                    &mut states[index],
                                    value,
                                    self.memory.as_ref(),
                                    &mut reservations,
                                )?;
                                if admitted && let Some(metrics) = &metrics {
                                    metrics
                                        .distinct_values_admitted
                                        .fetch_add(1, Ordering::Relaxed);
                                }
                            }
                        }
                        Some(array) if matches!(aggregate.func, AggFunc::Count) => {
                            let nulls = array.nulls();
                            for (row, code) in codes.iter().enumerate() {
                                if nulls.is_none_or(|nulls| nulls.is_valid(row)) {
                                    counts[cell_of(*code)] += 1;
                                }
                            }
                            for (cell, count) in
                                counts.into_iter().enumerate().filter(|(_, n)| *n > 0)
                            {
                                let slot = if cell == null_cell {
                                    null_slot
                                } else {
                                    slots[cell]
                                };
                                let states = unsafe { &mut *slot };
                                if let AggregateState::Count(total) = &mut states[index] {
                                    *total = total
                                        .checked_add(count)
                                        .ok_or_else(|| exec_err("COUNT overflow"))?;
                                }
                            }
                        }
                        Some(array) if array.data_type() == &DataType::Float64 => {
                            let values = array.as_primitive::<Float64Type>();
                            let nulls = values.nulls();
                            let mut sums = vec![0_f64; cells];
                            let mut mins = vec![f64::INFINITY; cells];
                            let mut maxs = vec![f64::NEG_INFINITY; cells];
                            for (row, (code, value)) in
                                codes.iter().zip(values.values().iter()).enumerate()
                            {
                                if nulls.is_none_or(|nulls| nulls.is_valid(row)) {
                                    let cell = cell_of(*code);
                                    counts[cell] += 1;
                                    sums[cell] += *value;
                                    mins[cell] = mins[cell].min(*value);
                                    maxs[cell] = maxs[cell].max(*value);
                                }
                            }
                            for cell in 0..cells {
                                if counts[cell] == 0 {
                                    continue;
                                }
                                let slot = if cell == null_cell {
                                    null_slot
                                } else {
                                    slots[cell]
                                };
                                let states = unsafe { &mut *slot };
                                states[index].update_numeric_batch(
                                    sums[cell],
                                    counts[cell],
                                    Some(mins[cell]),
                                    Some(maxs[cell]),
                                )?;
                            }
                        }
                        Some(array) => {
                            let mut sums = vec![0_i128; cells];
                            let mut mins = vec![i64::MAX; cells];
                            let mut maxs = vec![i64::MIN; cells];
                            let mut visit = |row: usize, value: i64| {
                                let cell = cell_of(codes[row]);
                                counts[cell] += 1;
                                sums[cell] += value as i128;
                                mins[cell] = mins[cell].min(value);
                                maxs[cell] = maxs[cell].max(value);
                            };
                            if array.data_type() == &DataType::Int32 {
                                let values = array.as_primitive::<Int32Type>();
                                let nulls = values.nulls();
                                for (row, value) in values.values().iter().enumerate() {
                                    if nulls.is_none_or(|nulls| nulls.is_valid(row)) {
                                        visit(row, *value as i64);
                                    }
                                }
                            } else {
                                let values = array.as_primitive::<Int64Type>();
                                let nulls = values.nulls();
                                for (row, value) in values.values().iter().enumerate() {
                                    if nulls.is_none_or(|nulls| nulls.is_valid(row)) {
                                        visit(row, *value);
                                    }
                                }
                            }
                            for cell in 0..cells {
                                if counts[cell] == 0 {
                                    continue;
                                }
                                let slot = if cell == null_cell {
                                    null_slot
                                } else {
                                    slots[cell]
                                };
                                let states = unsafe { &mut *slot };
                                states[index].update_integer_batch(
                                    sums[cell],
                                    counts[cell],
                                    Some(mins[cell]),
                                    Some(maxs[cell]),
                                )?;
                            }
                        }
                    }
                }
                continue;
            }
            for row in 0..batch.num_rows() {
                if row % 1024 == 0
                    && let Some(memory) = &self.memory
                {
                    memory.check_cancelled()?;
                }
                let accumulators: &mut Vec<Accumulator> = if let Some(codes) = coded_codes {
                    let slot = match codes[row] {
                        NULL_CODE => null_slot,
                        code => slots[code as usize],
                    };
                    // SAFETY: `slot` points at a value of `groups`, which is
                    // neither inserted into nor removed from during this row
                    // loop, and no other reference to that value is live.
                    unsafe { &mut *slot }
                } else {
                    let key = if prepared.len() == 1 {
                        InlineGroupKey::Single(prepared[0].key(row))
                    } else {
                        InlineGroupKey::Multiple(
                            prepared.iter().map(|keys| keys.key(row)).collect(),
                        )
                    };
                    // Use the entry probe for both admission and lookup. The old
                    // contains_key + entry sequence hashed and probed every group
                    // key twice, including every row of high-cardinality scans.
                    match groups.entry(key) {
                        Entry::Occupied(entry) => entry.into_mut(),
                        Entry::Vacant(entry) => {
                            if let Some(memory) = &self.memory {
                                reservations.reserve(
                                    memory,
                                    estimated_group_bytes(
                                        entry.key().as_slice(),
                                        self.aggregates.len(),
                                    ),
                                )?;
                            }
                            if let Some(metrics) = &metrics {
                                metrics.groups_created.fetch_add(1, Ordering::Relaxed);
                            }
                            entry.insert(self.new_states())
                        }
                    }
                };
                if let Some(values) = count_sum_i64 {
                    let [
                        AggregateState::Count(count),
                        AggregateState::IntegerSum {
                            sum,
                            count: sum_count,
                        },
                    ] = accumulators.as_mut_slice()
                    else {
                        return Err(exec_err("COUNT/SUM aggregate state layout mismatch"));
                    };
                    *count += 1;
                    if !values.is_null(row) {
                        *sum = sum
                            .checked_add(values.value(row) as i128)
                            .ok_or_else(|| exec_err("integer SUM overflow"))?;
                        *sum_count = sum_count
                            .checked_add(1)
                            .ok_or_else(|| exec_err("integer SUM count overflow"))?;
                    }
                    continue;
                }
                for (index, aggregate) in self.aggregates.iter().enumerate() {
                    if matches!(aggregate.func, AggFunc::Count) && aggregate.column == "*" {
                        accumulators[index].update_count()?;
                    } else if matches!(accumulators[index], AggregateState::ArrayAgg { .. }) {
                        if let Some(filter) = aggregate_filter_arrays[index]
                            && (filter.is_null(row) || !filter.as_boolean().value(row))
                        {
                            continue;
                        }
                        let array =
                            aggregate_arrays[index].expect("ARRAY_AGG requires an input value");
                        let value: AggregateValue = extract_key(array, row).into();
                        let order_keys = aggregate_order_arrays[index]
                            .as_ref()
                            .into_iter()
                            .flatten()
                            .map(|key| extract_key(key, row).into())
                            .collect::<Vec<AggregateValue>>();
                        let growth =
                            accumulators[index].array_agg_update_growth(&value, &order_keys)?;
                        if let Some(memory) = &self.memory {
                            reservations.reserve(memory, growth)?;
                        }
                        let admitted = accumulators[index].update_array_agg(value, order_keys)?;
                        debug_assert_eq!(admitted, growth);
                    } else if let Some(array) = aggregate_arrays[index]
                        && array.is_null(row)
                        && matches!(accumulators[index], AggregateState::ColumnReadProfile(_))
                    {
                        // A profile counts the nulls the other states skip.
                        accumulators[index].fold_sketch_row(array, row, &mut sketch_text)?;
                    } else if let Some(array) = aggregate_arrays[index]
                        && !array.is_null(row)
                    {
                        if aggregate.needs_distinct_state() {
                            let value: AggregateValue = extract_key(array, row).into();
                            let admitted = admit_distinct_value(
                                &mut accumulators[index],
                                value,
                                self.memory.as_ref(),
                                &mut reservations,
                            )?;
                            if admitted && let Some(metrics) = &metrics {
                                metrics
                                    .distinct_values_admitted
                                    .fetch_add(1, Ordering::Relaxed);
                            }
                        } else if matches!(aggregate.func, AggFunc::Count) {
                            accumulators[index].update_count()?;
                        } else if accumulators[index].is_sketch() {
                            let before = accumulators[index].sketch_bytes();
                            accumulators[index].fold_sketch_row(array, row, &mut sketch_text)?;
                            charge_sketch_growth(
                                &accumulators[index],
                                before,
                                self.memory.as_ref(),
                                &mut reservations,
                            )?;
                        } else if matches!(accumulators[index], AggregateState::Exact { .. }) {
                            accumulators[index].update_exact(extract_key(array, row).into())?;
                        } else if let AggregateState::Number(t) = &mut accumulators[index] {
                            t.add_row(array, row)?;
                        } else if let AggregateState::Interval(t) = &mut accumulators[index] {
                            t.add_row(array, row)?;
                        } else if let AggregateState::MultimapAgg(m) = &mut accumulators[index] {
                            m.add_row(array, row, self.memory.as_ref(), &mut reservations)?;
                        } else if let AggregateState::MapAgg(m) = &mut accumulators[index] {
                            m.add_row(array, row, self.memory.as_ref(), &mut reservations)?;
                        } else if let AggregateState::Histogram(h) = &mut accumulators[index] {
                            h.add(
                                extract_key(array, row).into(),
                                1,
                                self.memory.as_ref(),
                                &mut reservations,
                            )?;
                        } else if let AggregateState::ApproxMostFrequent(h) =
                            &mut accumulators[index]
                        {
                            h.offer(
                                approx_most_frequent_key(array, row),
                                1,
                                self.memory.as_ref(),
                                &mut reservations,
                            )?;
                        } else if let AggregateState::Keyed(k) = &mut accumulators[index] {
                            k.add_row(array, row, self.memory.as_ref(), &mut reservations)?;
                        } else if let AggregateState::Distribution(stats) = &mut accumulators[index]
                        {
                            stats.add_row(array, row)?;
                        } else if let AggregateState::Regression(summary) = &mut accumulators[index]
                        {
                            summary.add_row(array, row)?;
                        } else if matches!(
                            accumulators[index],
                            AggregateState::BoolAnd(_) | AggregateState::BoolOr(_)
                        ) {
                            accumulators[index].update_boolean(array.as_boolean().value(row))?;
                        } else if matches!(
                            accumulators[index],
                            AggregateState::Utf8Min(_)
                                | AggregateState::Utf8Max(_)
                                | AggregateState::StringAgg { .. }
                        ) {
                            let value = extract_utf8_value(array, row)?;
                            accumulators[index].update_utf8(&value)?;
                        } else if matches!(
                            accumulators[index],
                            AggregateState::DecimalSum { .. } | AggregateState::DecimalAvg { .. }
                        ) {
                            accumulators[index].update_decimal(
                                array
                                    .as_primitive::<arrow::datatypes::Decimal128Type>()
                                    .value(row),
                            )?;
                        } else if matches!(
                            accumulators[index],
                            AggregateState::IntegerSum { .. }
                                | AggregateState::IntegerMin(_)
                                | AggregateState::IntegerMax(_)
                                | AggregateState::BitwiseAnd(_)
                                | AggregateState::BitwiseOr(_)
                                | AggregateState::BitwiseXor(_)
                        ) {
                            let value = if array.data_type() == &DataType::Int8 {
                                array
                                    .as_primitive::<arrow::datatypes::Int8Type>()
                                    .value(row) as i64
                            } else if array.data_type() == &DataType::Int16 {
                                array
                                    .as_primitive::<arrow::datatypes::Int16Type>()
                                    .value(row) as i64
                            } else if array.data_type() == &DataType::Int32 {
                                array.as_primitive::<Int32Type>().value(row) as i64
                            } else {
                                array.as_primitive::<Int64Type>().value(row)
                            };
                            accumulators[index].update_integer(value)?;
                        } else {
                            accumulators[index].update_numeric(extract_f64(array, row)?)?;
                        }
                    }
                }
            }
        }
        Ok((
            groups
                .into_iter()
                .map(|(key, states)| (key.into_vec(), states))
                .collect(),
            reservations.into_guards(),
        ))
    }

    fn collect_dense_i64_count_sum_states(
        &mut self,
    ) -> Result<(GroupStateMap, Vec<MemoryReservation>)> {
        const MAX_DENSE_SLOTS: usize = 1 << 20;
        const MAX_SLOTS_PER_ROW: usize = 8;
        let mut dense = Vec::<DenseCountSumState>::new();
        let mut sparse = AHashMap::<i64, DenseCountSumState>::new();
        let mut null = None::<DenseCountSumState>;
        let mut rows_seen = 0usize;
        let mut reservations = ReservationSlab::default();
        let metrics = self
            .memory
            .as_ref()
            .map(|memory| aggregate_metrics(memory.query()))
            .transpose()?;

        while let Some(batch) = self.source.next_batch()? {
            if let Some(metrics) = &metrics {
                metrics
                    .input_rows
                    .fetch_add(batch.num_rows() as u64, Ordering::Relaxed);
            }
            let _input_memory = if self.input_already_reserved {
                None
            } else {
                self.memory
                    .as_ref()
                    .map(|account| account.reserve(batch.get_array_memory_size() as u64))
                    .transpose()?
            };
            let schema = batch.schema();
            let keys = batch
                .column(
                    schema
                        .index_of(&self.group_by[0])
                        .expect("validated group key"),
                )
                .as_primitive::<Int64Type>();
            let values = batch
                .column(
                    schema
                        .index_of(&self.aggregates[1].column)
                        .expect("validated aggregate input"),
                )
                .as_primitive::<Int64Type>();
            rows_seen = rows_seen.saturating_add(batch.num_rows());

            for row in 0..batch.num_rows() {
                if row % 1024 == 0
                    && let Some(memory) = &self.memory
                {
                    memory.check_cancelled()?;
                }
                let mut hash_backed = false;
                let state = if keys.is_null(row) {
                    hash_backed = true;
                    null.get_or_insert_with(DenseCountSumState::default)
                } else {
                    let key = keys.value(row);
                    let dense_index = usize::try_from(key).ok().filter(|index| {
                        *index < MAX_DENSE_SLOTS
                            && *index < rows_seen.saturating_mul(MAX_SLOTS_PER_ROW)
                    });
                    if let Some(index) = dense_index {
                        // Most rows hit a dense group already seen earlier in
                        // this batch or a previous one. Check that slot first
                        // so this hot path avoids hashing the same key through
                        // `sparse` on every row. A key may have entered sparse
                        // before the dense admission threshold grew, so probe
                        // sparse only when its dense slot is not occupied.
                        if dense.get(index).is_some_and(|state| state.occupied) {
                            &mut dense[index]
                        } else if let Some(state) = sparse.get_mut(&key) {
                            state
                        } else {
                            if index >= dense.len() {
                                let new_len = index
                                    .saturating_add(1)
                                    .next_power_of_two()
                                    .min(MAX_DENSE_SLOTS);
                                let additional = new_len - dense.len();
                                if let Some(memory) = &self.memory {
                                    reservations.reserve(
                                        memory,
                                        (additional * size_of::<DenseCountSumState>()) as u64,
                                    )?;
                                }
                                dense.resize(new_len, DenseCountSumState::default());
                            }
                            &mut dense[index]
                        }
                    } else {
                        hash_backed = true;
                        sparse.entry(key).or_default()
                    }
                };
                if !state.occupied {
                    state.occupied = true;
                    if hash_backed && let Some(memory) = &self.memory {
                        reservations
                            .reserve(memory, estimated_group_bytes(&[GroupKey::Int64(0)], 2))?;
                    }
                    if let Some(metrics) = &metrics {
                        metrics.groups_created.fetch_add(1, Ordering::Relaxed);
                    }
                }
                state.count = state
                    .count
                    .checked_add(1)
                    .ok_or_else(|| exec_err("COUNT overflow"))?;
                if !values.is_null(row) {
                    state.sum = state
                        .sum
                        .checked_add(values.value(row) as i128)
                        .ok_or_else(|| exec_err("integer SUM overflow"))?;
                    state.sum_count = state
                        .sum_count
                        .checked_add(1)
                        .ok_or_else(|| exec_err("integer SUM count overflow"))?;
                }
            }
        }

        let states = |state: DenseCountSumState| {
            vec![
                AggregateState::Count(state.count),
                AggregateState::IntegerSum {
                    sum: state.sum,
                    count: state.sum_count,
                },
            ]
        };
        let mut groups = Vec::with_capacity(
            dense.iter().filter(|state| state.occupied).count()
                + sparse.len()
                + usize::from(null.is_some()),
        );
        groups.extend(
            dense
                .into_iter()
                .enumerate()
                .filter(|(_, state)| state.occupied)
                .map(|(key, state)| (vec![GroupKey::Int64(key as i64)], states(state))),
        );
        groups.extend(
            sparse
                .into_iter()
                .map(|(key, state)| (vec![GroupKey::Int64(key)], states(state))),
        );
        if let Some(state) = null {
            groups.push((vec![GroupKey::Null], states(state)));
        }
        Ok((groups, reservations.into_guards()))
    }

    /// COUNT(*) and SUM over one string key, the shape every "by country"
    /// partial takes on a worker. A batch's key column is coded once (see
    /// `prepare_keys`); rows then index a per-batch state vector by code —
    /// no hashing, no key materialisation per row — and the batch's few
    /// distinct values are merged into the global map once per batch.
    fn collect_coded_string_count_sum_states<T: arrow::datatypes::ArrowPrimitiveType>(
        &mut self,
        decimal_scale: Option<i8>,
    ) -> Result<(GroupStateMap, Vec<MemoryReservation>)>
    where
        T::Native: Into<i128>,
    {
        let mut global: AHashMap<GroupKey, DenseCountSumState> = AHashMap::new();
        let mut null = None::<DenseCountSumState>;
        let mut reservations = ReservationSlab::default();
        let metrics = self
            .memory
            .as_ref()
            .map(|memory| aggregate_metrics(memory.query()))
            .transpose()?;

        while let Some(batch) = self.source.next_batch()? {
            if let Some(metrics) = &metrics {
                metrics
                    .input_rows
                    .fetch_add(batch.num_rows() as u64, Ordering::Relaxed);
            }
            let _input_memory = if self.input_already_reserved {
                None
            } else {
                self.memory
                    .as_ref()
                    .map(|account| account.reserve(batch.get_array_memory_size() as u64))
                    .transpose()?
            };
            let schema = batch.schema();
            let keys = batch.column(
                schema
                    .index_of(&self.group_by[0])
                    .expect("validated group key"),
            );
            let values = batch
                .column(
                    schema
                        .index_of(&self.aggregates[1].column)
                        .expect("validated aggregate input"),
                )
                .as_primitive::<T>();
            let PreparedKeys::Coded { codes, table } = prepare_keys(keys) else {
                return Err(exec_err("string group key was not coded"));
            };
            if let Some(memory) = &self.memory {
                reservations.reserve(
                    memory,
                    (table.len() * size_of::<DenseCountSumState>()) as u64,
                )?;
            }
            let mut dense = vec![DenseCountSumState::default(); table.len()];
            for (row, code) in codes.iter().enumerate() {
                if row % 1024 == 0
                    && let Some(memory) = &self.memory
                {
                    memory.check_cancelled()?;
                }
                let state = if *code == NULL_CODE {
                    null.get_or_insert_with(DenseCountSumState::default)
                } else {
                    &mut dense[*code as usize]
                };
                state.occupied = true;
                state.count = state
                    .count
                    .checked_add(1)
                    .ok_or_else(|| exec_err("COUNT overflow"))?;
                if !values.is_null(row) {
                    state.sum = state
                        .sum
                        .checked_add(values.value(row).into())
                        .ok_or_else(|| exec_err("integer SUM overflow"))?;
                    state.sum_count = state
                        .sum_count
                        .checked_add(1)
                        .ok_or_else(|| exec_err("integer SUM count overflow"))?;
                }
            }
            for (key, partial) in table.into_iter().zip(dense) {
                if !partial.occupied {
                    continue;
                }
                let state = match global.entry(key) {
                    Entry::Occupied(entry) => entry.into_mut(),
                    Entry::Vacant(entry) => {
                        if let Some(memory) = &self.memory {
                            reservations.reserve(
                                memory,
                                estimated_group_bytes(std::slice::from_ref(entry.key()), 2),
                            )?;
                        }
                        if let Some(metrics) = &metrics {
                            metrics.groups_created.fetch_add(1, Ordering::Relaxed);
                        }
                        entry.insert(DenseCountSumState::default())
                    }
                };
                state.occupied = true;
                state.count = state
                    .count
                    .checked_add(partial.count)
                    .ok_or_else(|| exec_err("COUNT overflow"))?;
                state.sum = state
                    .sum
                    .checked_add(partial.sum)
                    .ok_or_else(|| exec_err("integer SUM overflow"))?;
                state.sum_count = state
                    .sum_count
                    .checked_add(partial.sum_count)
                    .ok_or_else(|| exec_err("integer SUM count overflow"))?;
            }
        }

        let states = |state: DenseCountSumState| {
            vec![
                AggregateState::Count(state.count),
                match decimal_scale {
                    Some(scale) => AggregateState::DecimalSum {
                        sum: state.sum,
                        count: state.sum_count,
                        scale,
                    },
                    None => AggregateState::IntegerSum {
                        sum: state.sum,
                        count: state.sum_count,
                    },
                },
            ]
        };
        let mut groups = Vec::with_capacity(global.len() + usize::from(null.is_some()));
        groups.extend(
            global
                .into_iter()
                .map(|(key, state)| (vec![key], states(state))),
        );
        if let Some(state) = null {
            if let Some(metrics) = &metrics {
                metrics.groups_created.fetch_add(1, Ordering::Relaxed);
            }
            groups.push((vec![GroupKey::Null], states(state)));
        }
        Ok((groups, reservations.into_guards()))
    }
}

/// Encodes each input batch as its own partial — every row a group, or
/// the few duplicates the batch holds — for a grouped partial that has
/// found it reduces nothing: the states cross the exchange as they would
/// from a table (COUNT 1, SUM the value, MIN and MAX the value), so the
/// final stage merges the same states, but through one small table that
/// is cleared per batch rather than a table of every group the task has
/// seen. The columnar table for every shape it carries, a row-path
/// aggregate over the one batch otherwise.
pub struct PartialBatchEncoder {
    group_by: Vec<String>,
    aggregates: Vec<AggExpr>,
    input_schema: SchemaRef,
    key_indices: Vec<usize>,
    value_indices: Vec<Option<usize>>,
    groups: Option<ColumnarGroups>,
    group_types: Vec<DataType>,
    output_types: Vec<DataType>,
    memory: Option<OperatorMemoryAccount>,
    /// The retained table's memory: grows to the largest batch, stays.
    table_memory: ReservationSlab,
}

impl PartialBatchEncoder {
    /// The encoder for a grouped shape over `input_schema`.
    pub fn new(
        input_schema: &SchemaRef,
        group_by: Vec<String>,
        aggregates: Vec<AggExpr>,
        memory: Option<OperatorMemoryAccount>,
    ) -> Result<Self> {
        let mut operator = HashAggregate::new(
            Box::new(crate::local_parallel::EmptyInput(Arc::clone(input_schema))),
            group_by,
            aggregates,
        )?;
        operator.memory = memory;
        operator.into_partial_batch_encoder()
    }

    /// The batch's rows as partial rows, with the reservation the encoded
    /// batch holds (None without an account).
    pub fn encode(
        &mut self,
        batch: &RecordBatch,
    ) -> Result<(RecordBatch, Option<MemoryReservation>)> {
        let rows = batch.num_rows();
        let metrics = self
            .memory
            .as_ref()
            .map(|memory| aggregate_metrics(memory.query()))
            .transpose()?;
        if let Some(metrics) = &metrics {
            metrics.input_rows.fetch_add(rows as u64, Ordering::Relaxed);
        }
        let Some(groups) = self.groups.as_mut() else {
            // The row paths: an aggregate over the one batch. Its states
            // are gone once the batch exists.
            let mut operator = HashAggregate::new(
                Box::new(OneBatch(
                    Some(batch.clone()),
                    Arc::clone(&self.input_schema),
                )),
                self.group_by.clone(),
                self.aggregates.clone(),
            )?;
            operator.memory = self.memory.clone();
            let (encoded, state_memory) =
                operator.into_partial_batch(&self.group_types, &self.output_types)?;
            drop(state_memory);
            let guard = self
                .memory
                .as_ref()
                .map(|memory| memory.reserve(encoded.get_array_memory_size() as u64))
                .transpose()?;
            return Ok((encoded, guard));
        };
        groups.clear();
        let keys = self
            .key_indices
            .iter()
            .map(|index| batch.column(*index).clone())
            .collect::<Vec<_>>();
        let values = self
            .value_indices
            .iter()
            .map(|index| {
                index
                    .map(|index| day_numbers(batch.column(index)))
                    .transpose()
            })
            .collect::<Result<Vec<_>>>()?;
        let values = values.iter().map(Option::as_ref).collect::<Vec<_>>();
        if let Some(memory) = &self.memory {
            memory.check_cancelled()?;
            let key_bytes = keys
                .iter()
                .map(|array| array.get_array_memory_size() as u64)
                .sum::<u64>();
            // Every row may be a group; the table keeps its allocation
            // across batches, so the slab grows to the largest batch.
            self.table_memory.ensure(
                memory,
                (rows as u64)
                    .saturating_mul(groups.slot_bytes())
                    .saturating_add(groups.auxiliary_bytes())
                    .saturating_add(groups.scratch_bytes(rows))
                    .saturating_add(key_bytes),
            )?;
        }
        let (created, _) = groups.push_batch(&keys, &values, rows)?;
        if let Some(metrics) = &metrics {
            metrics
                .groups_created
                .fetch_add(created as u64, Ordering::Relaxed);
        }
        let guard = self
            .memory
            .as_ref()
            .map(|memory| memory.reserve(groups.encoded_bytes() * 3 / 2))
            .transpose()?;
        let encoded = columnar_partial_batch(groups, &self.group_types, &self.output_types)?;
        Ok((encoded, guard))
    }
}

/// A source of one batch.
struct OneBatch(Option<RecordBatch>, SchemaRef);

impl BatchOperator for OneBatch {
    fn schema(&self) -> &SchemaRef {
        &self.1
    }
    fn next_batch(&mut self) -> Result<Option<RecordBatch>> {
        Ok(self.0.take())
    }
}

fn int32_dictionary(array: &ArrayRef) -> Option<&Int32DictionaryArray> {
    match array.data_type() {
        DataType::Dictionary(key_type, _) if key_type.as_ref() == &DataType::Int32 => {
            array.as_any().downcast_ref::<Int32DictionaryArray>()
        }
        _ => None,
    }
}

/// Indices of the dictionary values that at least one non-null key references.
fn used_dictionary_indices(dictionary: &Int32DictionaryArray) -> impl Iterator<Item = usize> {
    let mut used = vec![false; dictionary.values().len()];
    for key in dictionary.keys().iter().flatten() {
        used[key as usize] = true;
    }
    used.into_iter()
        .enumerate()
        .filter_map(|(index, used)| used.then_some(index))
}

/// Whether a whole batch of this column can be folded into an accumulator
/// with one call: integers and floats for SUM/AVG/MIN/MAX/COUNT.
/// An approximate aggregate's input for one batch: a dictionary whose keys
/// the row folds do not read directly (anything but Int32) as its values;
/// every other array as it is. Dates and timestamps fold as themselves.
fn sketch_input(array: &ArrayRef) -> Result<ArrayRef> {
    Ok(match array.data_type() {
        DataType::Dictionary(key, values) if key.as_ref() != &DataType::Int32 => {
            arrow::compute::cast(array, values)?
        }
        _ => Arc::clone(array),
    })
}

/// Charge a sketch state's growth since `before` (its bytes before the
/// fold) to the operator's slab. A sketch is bounded — a few kilobytes at
/// the statistics precision — so the charge follows the fold.
fn charge_sketch_growth(
    state: &AggregateState,
    before: u64,
    memory: Option<&OperatorMemoryAccount>,
    reservations: &mut ReservationSlab,
) -> Result<()> {
    if let Some(memory) = memory {
        let after = state.sketch_bytes();
        if after > before {
            reservations.reserve(memory, after - before)?;
        }
    }
    Ok(())
}

/// An approximate aggregate's argument must be a column the sketch can
/// fold: any sketchable type for `APPROX_COUNT_DISTINCT`; a numeric type
/// (integers, floats, decimals) for `APPROX_PERCENTILE`, which also needs
/// its percentiles.
fn validate_approximate(agg: &AggExpr, source_schema: &SchemaRef) -> Result<()> {
    if agg.column == "*" {
        return Err(exec_err(format!(
            "{} requires a column argument",
            agg.output_name()
        )));
    }
    let index = source_schema
        .index_of(&agg.column)
        .map_err(|_| exec_err(format!("aggregate column '{}' not in input", agg.column)))?;
    let data_type = source_schema.field(index).data_type();
    match agg.func {
        AggFunc::ApproxDistinct | AggFunc::ApproxDistinctState | AggFunc::ColumnStatistics => {
            if agg.func == AggFunc::ApproxDistinct {
                if let Some(p) = agg.hll_precision {
                    if agg.sql_hll {
                        HllSketch::sql_distinct(p)?;
                    } else {
                        HllSketch::new(p)?;
                    }
                } else if !matches!(
                    logical_data_type(data_type),
                    DataType::Boolean | DataType::Null
                ) {
                    return Err(kaveon_core::KaveonError::InvalidFunctionArgument(
                        "APPROX_DISTINCT standard error must be between 0.0040625 and 0.26".into(),
                    ));
                }
                if data_type == &DataType::Null {
                    return Ok(());
                }
            }
            if !kaveon_core::sketch::sketchable(data_type) {
                return Err(exec_err(format!(
                    "{} cannot sketch a column of type {data_type}",
                    agg.output_name()
                )));
            }
        }
        AggFunc::MergeHll => {
            if data_type != &DataType::Utf8 {
                return Err(kaveon_core::KaveonError::FunctionNotFound(
                    "MERGE requires a HyperLogLog".into(),
                ));
            }
        }
        AggFunc::ApproxSet => {
            let logical = logical_data_type(data_type);
            if !matches!(
                logical,
                DataType::Null
                    | DataType::Int8
                    | DataType::Int16
                    | DataType::Int32
                    | DataType::Int64
                    | DataType::Decimal128(_, _)
                    | DataType::Decimal256(_, _)
                    | DataType::Float32
                    | DataType::Float64
                    | DataType::Utf8
                    | DataType::LargeUtf8
                    | DataType::Utf8View
            ) && !matches!(data_type, DataType::Dictionary(_, value) if matches!(value.as_ref(), DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View))
            {
                return Err(kaveon_core::KaveonError::FunctionNotFound(format!(
                    "APPROX_SET supports BIGINT, DOUBLE, REAL, DECIMAL, and VARCHAR inputs, got {data_type}"
                )));
            }
        }
        AggFunc::ApproxPercentile => {
            let data_type = weighted::value_type(data_type);
            let logical = logical_data_type(data_type);
            if logical != &DataType::Null && !kaveon_core::sketch::quantile_sketchable(data_type)
                || matches!(logical, DataType::Date32 | DataType::Timestamp(_, _))
            {
                return Err(exec_err(format!(
                    "APPROX_PERCENTILE requires a numeric column, got {data_type}"
                )));
            }
            agg.percentiles()?.validate()?;
        }
        AggFunc::ApproxMostFrequent => {
            agg.approx_most_frequent
                .ok_or_else(|| exec_err("APPROX_MOST_FREQUENT requires buckets and capacity"))?
                .validate()?;
            if !matches!(
                logical_data_type(data_type),
                DataType::Int32
                    | DataType::Int64
                    | DataType::Utf8
                    | DataType::Utf8View
                    | DataType::LargeUtf8
                    | DataType::Null
            ) {
                return Err(KaveonError::FunctionNotFound(format!(
                    "APPROX_MOST_FREQUENT supports BIGINT and VARCHAR values, got {data_type}"
                )));
            }
        }
        _ => {}
    }
    Ok(())
}

/// SQL percentiles preserve the value domain through partial and final stages.
pub fn percentile_output_type(input: &DataType, list: bool) -> DataType {
    let item = match logical_data_type(weighted::value_type(input)) {
        DataType::Float64 => DataType::Float64,
        DataType::Float32 | DataType::Decimal128(_, _) => DataType::Float32,
        _ => DataType::Int64,
    };
    if list {
        DataType::List(Arc::new(Field::new("item", item, true)))
    } else {
        item
    }
}

/// Build the same Arrow column for a local aggregate, merged workers or
/// a version-pinned statistics answer. Preserve a null list on empty input.
pub fn percentile_column(
    values: Vec<Option<Vec<Option<f64>>>>,
    output: &DataType,
) -> Result<ArrayRef> {
    use arrow::array::{ListArray, PrimitiveArray};
    use arrow::datatypes::{Float32Type, Float64Type, Int64Type};
    let (item, list) = match output {
        DataType::List(field) => (field.data_type(), true),
        other => (other, false),
    };
    macro_rules! build {
        ($ty:ty,$convert:expr) => {{
            if list {
                Arc::new(ListArray::from_iter_primitive::<$ty, _, _>(
                    values
                        .into_iter()
                        .map(|group| group.map(|v| v.into_iter().map(|n| n.map($convert)))),
                )) as ArrayRef
            } else {
                Arc::new(PrimitiveArray::<$ty>::from_iter(
                    values
                        .into_iter()
                        .map(|group| group.and_then(|v| v[0]).map($convert)),
                )) as ArrayRef
            }
        }};
    }
    Ok(match item {
        DataType::Float64 => build!(Float64Type, std::convert::identity),
        DataType::Float32 => build!(Float32Type, |v| v as f32),
        DataType::Int64 => build!(Int64Type, |v: f64| {
            // Interpolated integer ties round toward positive infinity.
            if v.fract() == -0.5 {
                v.ceil() as i64
            } else {
                v.round() as i64
            }
        }),
        _ => return Err(exec_err(format!("invalid percentile output {output}"))),
    })
}

fn check_percentile_value(array: &ArrayRef, row: usize) -> Result<()> {
    if array.is_null(row) {
        return Ok(());
    }
    use arrow::datatypes::{Float32Type, Float64Type, Int64Type};
    let invalid = |s: String| kaveon_core::KaveonError::InvalidFunctionArgument(s);
    match array.data_type() {
        DataType::Int64 => {
            let value = array.as_primitive::<Int64Type>().value(row);
            if (value as f64) as i64 != value {
                return Err(invalid(format!(
                    "no exact double representation for long: {value}"
                )));
            }
        }
        DataType::Float64 if !array.as_primitive::<Float64Type>().value(row).is_finite() => {
            return Err(invalid("percentile value must be finite".into()));
        }
        DataType::Float32 if !array.as_primitive::<Float32Type>().value(row).is_finite() => {
            return Err(invalid("percentile value must be finite".into()));
        }
        DataType::Dictionary(key, _) if key.as_ref() == &DataType::Int32 => {
            let dict = array.as_dictionary::<arrow::datatypes::Int32Type>();
            return check_percentile_value(dict.values(), dict.keys().value(row) as usize);
        }
        _ => {}
    }
    Ok(())
}

pub fn array_agg_list_column(
    values: Vec<Option<Vec<AggregateValue>>>,
    item_type: &DataType,
) -> Result<ArrayRef> {
    use arrow::array::{
        BooleanBuilder, Decimal128Builder, Float64Builder, Int32Builder, Int64Builder,
        StringBuilder,
    };
    macro_rules! build_list {
        ($builder:ty, $convert:expr) => {{
            let mut builder = arrow::array::ListBuilder::new(<$builder>::new());
            for list in values {
                if let Some(items) = list {
                    for item in items {
                        match item {
                            AggregateValue::Null => builder.values().append_null(),
                            value => builder.values().append_value(($convert)(value)?),
                        }
                    }
                    builder.append(true);
                } else {
                    builder.append(false);
                }
            }
            Ok(Arc::new(builder.finish()) as ArrayRef)
        }};
    }
    match item_type {
        DataType::Boolean => build_list!(BooleanBuilder, |value| match value {
            AggregateValue::Bool(value) => Ok(value),
            _ => Err(exec_err("ARRAY_AGG boolean value type changed")),
        }),
        DataType::Int32 => build_list!(Int32Builder, |value| match value {
            AggregateValue::Int32(value) => Ok(value),
            _ => Err(exec_err("ARRAY_AGG INT value type changed")),
        }),
        DataType::Int64 => build_list!(Int64Builder, |value| match value {
            AggregateValue::Int64(value) => Ok(value),
            _ => Err(exec_err("ARRAY_AGG BIGINT value type changed")),
        }),
        DataType::Decimal128(precision, scale) => {
            let values_builder =
                Decimal128Builder::new().with_precision_and_scale(*precision, *scale)?;
            let mut builder = arrow::array::ListBuilder::new(values_builder);
            for list in values {
                if let Some(items) = list {
                    for item in items {
                        match item {
                            AggregateValue::Null => builder.values().append_null(),
                            AggregateValue::Decimal128(value, actual_scale)
                                if actual_scale == *scale =>
                            {
                                builder.values().append_value(value);
                            }
                            AggregateValue::Decimal128(_, actual_scale) => {
                                return Err(exec_err(format!(
                                    "ARRAY_AGG DECIMAL scale changed from {scale} to {actual_scale}"
                                )));
                            }
                            _ => {
                                return Err(exec_err("ARRAY_AGG DECIMAL value type changed"));
                            }
                        }
                    }
                    builder.append(true);
                } else {
                    builder.append(false);
                }
            }
            Ok(Arc::new(builder.finish()) as ArrayRef)
        }
        DataType::Float64 => build_list!(Float64Builder, |value| match value {
            AggregateValue::Float64Bits(value) => Ok(f64::from_bits(value)),
            _ => Err(exec_err("ARRAY_AGG DOUBLE value type changed")),
        }),
        DataType::Utf8 => build_list!(StringBuilder, |value| match value {
            AggregateValue::Utf8(value) => Ok(value),
            _ => Err(exec_err("ARRAY_AGG VARCHAR value type changed")),
        }),
        _ => Err(exec_err(format!(
            "ARRAY_AGG does not support values of type {item_type}"
        ))),
    }
}

fn foldable(array: &ArrayRef) -> bool {
    matches!(
        array.data_type(),
        DataType::Int64 | DataType::Int32 | DataType::Float64
    )
}

fn fold_integer_values(
    state: &mut AggregateState,
    values: impl Iterator<Item = i64>,
    count: u64,
) -> Result<bool> {
    match state {
        state @ (AggregateState::IntegerSum { .. } | AggregateState::Avg { .. }) => {
            if count > 0 {
                let sum = values.map(i128::from).sum();
                state.update_integer_batch(sum, count, None, None)?;
            }
        }
        state @ AggregateState::IntegerMin(_) => {
            if let Some(min) = values.min() {
                state.update_integer_batch(0, 1, Some(min), None)?;
            }
        }
        state @ AggregateState::IntegerMax(_) => {
            if let Some(max) = values.max() {
                state.update_integer_batch(0, 1, None, Some(max))?;
            }
        }
        _ => return Ok(false),
    }
    Ok(true)
}

/// Fold an ungrouped batch into `state` when both sides allow it; returns
/// false when the per-row path must handle this state (decimals, text,
/// exact and distinct states).
fn fold_batch_into(state: &mut AggregateState, array: &ArrayRef) -> Result<bool> {
    match (state, array.data_type()) {
        (
            state @ (AggregateState::IntegerSum { .. }
            | AggregateState::IntegerMin(_)
            | AggregateState::IntegerMax(_)
            | AggregateState::Avg { .. }),
            DataType::Int64 | DataType::Int32,
        ) => {
            if array.data_type() == &DataType::Int32 {
                let values = array.as_primitive::<Int32Type>();
                let count = (values.len() - values.null_count()) as u64;
                match values.nulls() {
                    None => fold_integer_values(
                        state,
                        values.values().iter().map(|value| *value as i64),
                        count,
                    )?,
                    Some(nulls) => fold_integer_values(
                        state,
                        values
                            .values()
                            .iter()
                            .enumerate()
                            .filter_map(|(row, value)| {
                                nulls.is_valid(row).then_some(*value as i64)
                            }),
                        count,
                    )?,
                };
            } else {
                let values = array.as_primitive::<Int64Type>();
                let count = (values.len() - values.null_count()) as u64;
                match values.nulls() {
                    None => fold_integer_values(state, values.values().iter().copied(), count)?,
                    Some(nulls) => fold_integer_values(
                        state,
                        values
                            .values()
                            .iter()
                            .enumerate()
                            .filter_map(|(row, value)| nulls.is_valid(row).then_some(*value)),
                        count,
                    )?,
                };
            }
            Ok(true)
        }
        (
            state @ (AggregateState::Utf8Min(_) | AggregateState::Utf8Max(_)),
            DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View | DataType::Dictionary(_, _),
        ) => {
            // The batch's extreme: over the dictionary's used values when the
            // column has one (a handful of comparisons), else over the rows.
            if let Some(extreme) =
                batch_text_extreme(array, matches!(state, AggregateState::Utf8Min(_)))
            {
                state.update_utf8(&extreme)?;
            }
            Ok(true)
        }
        (
            state @ (AggregateState::Sum { .. }
            | AggregateState::Avg { .. }
            | AggregateState::Min(_)
            | AggregateState::Max(_)),
            DataType::Float64,
        ) => {
            let values = array.as_primitive::<Float64Type>();
            let (mut sum, mut count, mut min, mut max) =
                (0_f64, 0_u64, f64::INFINITY, f64::NEG_INFINITY);
            let mut visit = |value: f64| {
                sum += value;
                count += 1;
                min = min.min(value);
                max = max.max(value);
            };
            match values.nulls() {
                None => values.values().iter().for_each(|value| visit(*value)),
                Some(nulls) => values
                    .values()
                    .iter()
                    .enumerate()
                    .filter(|(row, _)| nulls.is_valid(*row))
                    .for_each(|(_, value)| visit(*value)),
            }
            if count > 0 {
                state.update_numeric_batch(sum, count, Some(min), Some(max))?;
            }
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// MIN or MAX of a text column over one batch, or None when every value is
/// null. A dictionary column only compares the values its keys reference.
fn batch_text_extreme(array: &ArrayRef, min: bool) -> Option<String> {
    fn extreme<'a>(values: impl Iterator<Item = Option<&'a str>>, min: bool) -> Option<String> {
        let mut best: Option<&str> = None;
        for value in values.flatten() {
            best = Some(match best {
                None => value,
                Some(current) if (min && value < current) || (!min && value > current) => value,
                Some(current) => current,
            });
        }
        best.map(str::to_owned)
    }
    match array.data_type() {
        DataType::Utf8 => extreme(array.as_string::<i32>().iter(), min),
        DataType::LargeUtf8 => extreme(array.as_string::<i64>().iter(), min),
        DataType::Utf8View => extreme(
            array
                .as_any()
                .downcast_ref::<StringViewArray>()
                .expect("Utf8View array must be a StringViewArray")
                .iter(),
            min,
        ),
        DataType::Dictionary(key_type, _) if key_type.as_ref() == &DataType::Int32 => {
            let dictionary = array
                .as_any()
                .downcast_ref::<Int32DictionaryArray>()
                .expect("dictionary key type must match schema");
            let values = dictionary.values();
            let mut used = vec![false; values.len()];
            for key in dictionary.keys().iter().flatten() {
                used[key as usize] = true;
            }
            let texts: Vec<Option<&str>> = match values.data_type() {
                DataType::Utf8 => {
                    let strings = values.as_string::<i32>();
                    (0..values.len())
                        .map(|index| {
                            (used[index] && !strings.is_null(index)).then(|| strings.value(index))
                        })
                        .collect()
                }
                DataType::LargeUtf8 => {
                    let strings = values.as_string::<i64>();
                    (0..values.len())
                        .map(|index| {
                            (used[index] && !strings.is_null(index)).then(|| strings.value(index))
                        })
                        .collect()
                }
                _ => return None,
            };
            extreme(texts.into_iter(), min)
        }
        _ => None,
    }
}

fn is_string_key_type(data_type: &DataType) -> bool {
    match data_type {
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => true,
        DataType::Dictionary(key_type, value_type) => {
            key_type.as_ref() == &DataType::Int32
                && matches!(
                    value_type.as_ref(),
                    DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
                )
        }
        _ => false,
    }
}

impl BatchOperator for HashAggregate {
    fn schema(&self) -> &SchemaRef {
        &self.output_schema
    }

    fn next_batch(&mut self) -> Result<Option<RecordBatch>> {
        if self.emitted {
            return Ok(None);
        }
        self.emitted = true;

        let (groups, _reservations) = self.collect_states()?;
        let num_aggs = self.aggregates.len();

        if groups.is_empty() && !self.group_by.is_empty() {
            return Ok(Some(RecordBatch::new_empty(self.output_schema.clone())));
        }

        let entries: Vec<(Vec<GroupKey>, Vec<Accumulator>)> = if groups.is_empty() {
            vec![(vec![], self.new_states())]
        } else {
            groups.into_iter().collect()
        };

        let output_bytes = entries.iter().fold(0_u64, |bytes, (keys, _)| {
            bytes.saturating_add(estimated_group_bytes(keys, num_aggs))
        });
        // Finalization clones and sorts retained ARRAY_AGG pairs, then copies
        // their values into the Arrow list. Reserve that transient workspace
        // while the retained accumulator state is still live.
        let output_bytes =
            output_bytes.saturating_add(entries.iter().fold(0_u64, |bytes, (_, states)| {
                bytes.saturating_add(states.iter().fold(0_u64, |bytes, state| match state {
                    AggregateState::ArrayAgg {
                        accounted_bytes, ..
                    } => bytes.saturating_add(accounted_bytes.saturating_mul(2)),
                    _ => bytes,
                }))
            }));
        let _output_memory = self
            .memory
            .as_ref()
            .map(|memory| memory.reserve(output_bytes))
            .transpose()?;
        let mut columns: Vec<ArrayRef> = Vec::with_capacity(self.group_by.len() + num_aggs);

        for (gi, col_name) in self.group_by.iter().enumerate() {
            let field = self.output_schema.field_with_name(col_name).unwrap();
            let arr = build_group_column(&entries, gi, field.data_type())?;
            columns.push(arr);
        }

        for ai in 0..self.aggregates.len() {
            match self
                .output_schema
                .field(self.group_by.len() + ai)
                .data_type()
            {
                ty if self.aggregates[ai].func == AggFunc::ApproxPercentile => {
                    let values = entries
                        .iter()
                        .map(|(_, states)| states[ai].percentile_result())
                        .collect::<Result<Vec<_>>>()?;
                    columns.push(percentile_column(values, ty)?);
                }
                ty if is_number(ty) => {
                    let values = entries
                        .iter()
                        .map(|(_, states)| match &states[ai] {
                            AggregateState::Number(t) => Ok(t.result()),
                            _ => Err(exec_err("invalid NUMBER aggregate")),
                        })
                        .collect::<Result<Vec<_>>>()?;
                    columns.push(crate::number::column(values)?);
                }
                ty if interval_type(ty) => {
                    let totals = entries
                        .iter()
                        .map(|(_, states)| match &states[ai] {
                            AggregateState::Interval(t) => Ok(*t),
                            _ => Err(exec_err("invalid interval aggregate")),
                        })
                        .collect::<Result<Vec<_>>>()?;
                    columns.push(interval_column(
                        totals.into_iter(),
                        ty,
                        self.aggregates[ai].func,
                    )?);
                }
                data_type @ (DataType::Int32 | DataType::Date32) => {
                    let values = entries
                        .iter()
                        .map(|(_, states)| {
                            states[ai]
                                .integer_result()?
                                .map(|v| {
                                    i32::try_from(v)
                                        .map_err(|_| exec_err("integer aggregate overflow"))
                                })
                                .transpose()
                        })
                        .collect::<Result<Vec<_>>>()?;
                    let days = Int32Array::from(values);
                    columns.push(if data_type == &DataType::Date32 {
                        arrow::compute::cast(&days, &DataType::Date32)?
                    } else {
                        Arc::new(days)
                    });
                }
                data_type @ (DataType::Int64 | DataType::Timestamp(_, _)) => {
                    let values = entries
                        .iter()
                        .map(|(_, states)| {
                            let result = if self.aggregates[ai].func == AggFunc::ApproxDistinct {
                                states[ai]
                                    .count_result()
                                    .map(|value| Some(i128::from(value)))
                            } else {
                                states[ai].integer_result()
                            }?;
                            result
                                .map(|value| {
                                    i64::try_from(value).map_err(|_| {
                                        if self.aggregates[ai].func == AggFunc::ApproxDistinct {
                                            exec_err("APPROX_DISTINCT exceeds BIGINT")
                                        } else {
                                            exec_err("integer SUM overflow")
                                        }
                                    })
                                })
                                .transpose()
                        })
                        .collect::<Result<Vec<_>>>()?;
                    let values = Int64Array::from(values);
                    columns.push(if matches!(data_type, DataType::Timestamp(_, _)) {
                        arrow::compute::cast(&values, data_type)?
                    } else {
                        Arc::new(values)
                    });
                }
                DataType::Decimal128(precision, scale) => {
                    let values = entries
                        .iter()
                        .map(|(_, states)| match &states[ai] {
                            AggregateState::Exact { .. } => states[ai].exact_result(),
                            AggregateState::DecimalSum { sum, count, .. } => {
                                Ok((*count > 0).then_some(*sum))
                            }
                            AggregateState::DecimalAvg { sum, count, .. } => (*count > 0)
                                .then(|| rounded_decimal_average(*sum, *count))
                                .transpose(),
                            AggregateState::Keyed(k) => match k.result()? {
                                FinalAggregateValue::Decimal(v, _) => Ok(v),
                                _ => Err(exec_err("keyed decimal mismatch")),
                            },
                            _ => Err(exec_err("decimal SUM output state mismatch")),
                        })
                        .collect::<Result<Vec<_>>>()?;
                    let array = arrow::array::Decimal128Array::from(values)
                        .with_precision_and_scale(*precision, *scale)?;
                    array.validate_decimal_precision(*precision)?;
                    columns.push(Arc::new(array));
                }
                DataType::UInt64 => {
                    let values: Result<Vec<Option<u64>>> = entries
                        .iter()
                        .map(|(_, accums)| match &accums[ai] {
                            AggregateState::Exact { .. } => accums[ai]
                                .exact_result()?
                                .map(|n| {
                                    u64::try_from(n)
                                        .map_err(|_| exec_err("UInt64 aggregate overflow"))
                                })
                                .transpose(),
                            _ => accums[ai].count_result().map(Some),
                        })
                        .collect();
                    columns.push(Arc::new(UInt64Array::from(values?)));
                }
                DataType::Utf8 => {
                    let values = entries
                        .iter()
                        .map(|(_, states)| states[ai].utf8_result())
                        .collect::<Result<Vec<_>>>()?;
                    columns.push(Arc::new(StringArray::from(
                        values
                            .iter()
                            .map(|value| value.as_deref())
                            .collect::<Vec<_>>(),
                    )));
                }
                DataType::LargeUtf8 => {
                    let values = entries
                        .iter()
                        .map(|(_, states)| states[ai].utf8_result())
                        .collect::<Result<Vec<_>>>()?;
                    columns.push(Arc::new(arrow::array::LargeStringArray::from(
                        values
                            .iter()
                            .map(|value| value.as_deref())
                            .collect::<Vec<_>>(),
                    )));
                }
                DataType::Null => {
                    for (_, states) in &entries {
                        if !matches!(&states[ai], AggregateState::Keyed(state) if state.kind == KeyedExtreme::kind(&DataType::Null) && state.pair[1] == AggregateValue::Null)
                        {
                            return Err(exec_err("expected a null keyed aggregate"));
                        }
                    }
                    columns.push(arrow::array::new_null_array(&DataType::Null, entries.len()));
                }
                DataType::Boolean => {
                    let values = entries
                        .iter()
                        .map(|(_, states)| states[ai].boolean_result())
                        .collect::<Result<Vec<_>>>()?;
                    columns.push(Arc::new(arrow::array::BooleanArray::from(values)));
                }
                DataType::Float32 => {
                    let values: Result<Vec<Option<f64>>> = entries
                        .iter()
                        .map(|(_, states)| states[ai].numeric_result())
                        .collect();
                    let wide = Float64Array::from(values?);
                    columns.push(arrow::compute::cast(&wide, &DataType::Float32)?);
                }
                data_type @ (DataType::Map(_, _) | DataType::List(_))
                    if matches!(
                        self.aggregates[ai].func,
                        AggFunc::MapAgg
                            | AggFunc::MultimapAgg
                            | AggFunc::MapUnion
                            | AggFunc::ApproxMostFrequent
                    ) =>
                {
                    let values = entries
                        .iter()
                        .map(|(_, states)| match &states[ai] {
                            AggregateState::MapAgg(h) => Ok(h.pairs()),
                            AggregateState::MultimapAgg(h) => Ok(h.0.clone()),
                            AggregateState::ApproxMostFrequent(h) => Ok(h.pairs()),
                            _ => Err(exec_err("invalid map_agg state")),
                        })
                        .collect::<Result<Vec<_>>>()?;
                    columns.push(map_agg_column(values, data_type)?);
                }
                data_type @ DataType::Map(_, _)
                    if matches!(self.aggregates[ai].func, AggFunc::Histogram) =>
                {
                    let values = entries
                        .iter()
                        .map(|(_, states)| match &states[ai] {
                            AggregateState::Histogram(h) => Ok(h.pairs()),
                            _ => Err(exec_err("invalid histogram state")),
                        })
                        .collect::<Result<Vec<_>>>()?;
                    columns.push(histogram_column(values, data_type)?);
                }
                DataType::List(field) => {
                    let values = entries
                        .iter()
                        .map(|(_, states)| states[ai].array_agg_result())
                        .collect::<Result<Vec<_>>>()?;
                    columns.push(array_agg_list_column(values, field.data_type())?);
                }
                _ => {
                    let values: Result<Vec<Option<f64>>> = entries
                        .iter()
                        .map(|(_, accums)| accums[ai].numeric_result())
                        .collect();
                    columns.push(Arc::new(Float64Array::from(values?)));
                }
            }
        }

        let batch = RecordBatch::try_new(self.output_schema.clone(), columns)?;
        Ok(Some(batch))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum GroupKey {
    Binary(Arc<[u8]>),
    Null,
    Bool(bool),
    Int32(i32),
    Int64(i64),
    UInt64(u64),
    Decimal128(i128, i8),
    /// Shared so a row's key is a reference count, not an allocation: a batch
    /// of a string column is interned once per distinct value, and every row
    /// of that value clones the same text.
    Utf8(Arc<str>),
    Float64Bits(u64),
}

/// A grouping column prepared for one batch. String columns — plain or
/// dictionary-encoded — are coded up front so the per-row work is an index
/// and a reference count; everything else is read row by row as before.
enum PreparedKeys<'a> {
    Direct(&'a ArrayRef),
    Coded {
        codes: Vec<u32>,
        table: Vec<GroupKey>,
    },
}

const NULL_CODE: u32 = u32::MAX;
/// Bound on the cells a combined multi-key code may address per batch.
const MAX_COMBINED_CELLS: usize = 1 << 16;

impl PreparedKeys<'_> {
    fn key(&self, row: usize) -> GroupKey {
        match self {
            Self::Direct(array) => extract_key(array, row),
            Self::Coded { codes, table } => match codes[row] {
                NULL_CODE => GroupKey::Null,
                code => table[code as usize].clone(),
            },
        }
    }
}

fn prepare_keys(array: &ArrayRef) -> PreparedKeys<'_> {
    match array.data_type() {
        DataType::Utf8 => intern_strings(array.as_string::<i32>().iter()),
        DataType::LargeUtf8 => intern_strings(array.as_string::<i64>().iter()),
        DataType::Utf8View => intern_strings(
            array
                .as_any()
                .downcast_ref::<StringViewArray>()
                .expect("Utf8View array must be a StringViewArray")
                .iter(),
        ),
        DataType::Dictionary(key_type, value_type)
            if key_type.as_ref() == &DataType::Int32
                && matches!(
                    value_type.as_ref(),
                    DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
                ) =>
        {
            let dictionary = array
                .as_any()
                .downcast_ref::<Int32DictionaryArray>()
                .expect("dictionary key type must match schema");
            let values = dictionary.values();
            // Only materialize referenced entries. A null index and a
            // valid index pointing at a null dictionary value must share
            // the same accumulator, even on the coded grouping path.
            let mut table = vec![GroupKey::Null; values.len()];
            let codes = dictionary
                .keys()
                .iter()
                .map(|key| {
                    let Some(key) = key else { return NULL_CODE };
                    let index = key as usize;
                    if matches!(table[index], GroupKey::Null) {
                        if values.is_null(index) {
                            return NULL_CODE;
                        }
                        table[index] = extract_key(values, index);
                    }
                    key as u32
                })
                .collect();
            PreparedKeys::Coded { codes, table }
        }
        _ => PreparedKeys::Direct(array),
    }
}

fn intern_strings<'a>(values: impl Iterator<Item = Option<&'a str>>) -> PreparedKeys<'static> {
    let mut seen: AHashMap<&'a str, u32> = AHashMap::new();
    let mut table: Vec<GroupKey> = Vec::new();
    let codes = values
        .map(|value| match value {
            None => NULL_CODE,
            Some(text) => *seen.entry(text).or_insert_with(|| {
                table.push(GroupKey::Utf8(Arc::from(text)));
                (table.len() - 1) as u32
            }),
        })
        .collect();
    PreparedKeys::Coded { codes, table }
}

type GroupStateMap = Vec<(Vec<GroupKey>, Vec<Accumulator>)>;

/// Bytes the partial encoding takes beside the states: the state bytes
/// again, or a few hundred bytes per group — two small byte vectors per
/// group and then the binary arrays, not pages.
pub fn partial_encoding_bytes(state_memory: &[MemoryReservation], groups: usize) -> u64 {
    state_memory
        .iter()
        .map(MemoryReservation::bytes)
        .sum::<u64>()
        .max((groups as u64).saturating_mul(256))
}

#[derive(Default)]
struct ReservationSlab {
    guards: Vec<MemoryReservation>,
    available: u64,
}

impl ReservationSlab {
    fn can_cover(&self, bytes: u64) -> bool {
        bytes <= self.available
    }

    fn ensure(&mut self, memory: &OperatorMemoryAccount, bytes: u64) -> Result<()> {
        if self.can_cover(bytes) {
            return Ok(());
        }
        let slab_bytes = AGGREGATE_RESERVATION_SLAB_BYTES.max(bytes);
        let guard = match memory.reserve(slab_bytes) {
            Ok(guard) => guard,
            Err(KaveonError::MemoryLimit(_)) if slab_bytes != bytes => memory.reserve(bytes)?,
            Err(error) => return Err(error),
        };
        self.available = self.available.saturating_add(guard.bytes());
        self.guards.push(guard);
        Ok(())
    }

    fn reserve(&mut self, memory: &OperatorMemoryAccount, bytes: u64) -> Result<()> {
        self.ensure(memory, bytes)?;
        self.consume(bytes);
        Ok(())
    }

    fn consume(&mut self, bytes: u64) {
        debug_assert!(bytes <= self.available);
        self.available -= bytes;
    }

    fn into_guards(self) -> Vec<MemoryReservation> {
        self.guards
    }
}

fn admit_distinct_value(
    state: &mut AggregateState,
    value: AggregateValue,
    memory: Option<&OperatorMemoryAccount>,
    reservations: &mut ReservationSlab,
) -> Result<bool> {
    if matches!(value, AggregateValue::Null) {
        return state.insert_distinct(value);
    }
    let bytes = estimated_distinct_value_bytes(&value);
    if let Some(memory) = memory {
        // The common path inserts with one set probe against already prepaid
        // memory. At slab boundaries, check membership before reserving so a
        // duplicate can never fail solely because no additional memory exists.
        if !reservations.can_cover(bytes) {
            if !distinct_value_is_new(state, &value) {
                return Ok(false);
            }
            reservations.ensure(memory, bytes)?;
        }
    }
    let inserted = state.insert_distinct(value)?;
    if inserted && memory.is_some() {
        reservations.consume(bytes);
    }
    Ok(inserted)
}

#[derive(Debug, PartialEq, Eq, Hash)]
enum InlineGroupKey {
    Empty,
    Single(GroupKey),
    Multiple(Vec<GroupKey>),
}
impl InlineGroupKey {
    fn as_slice(&self) -> &[GroupKey] {
        match self {
            Self::Empty => &[],
            Self::Single(key) => std::slice::from_ref(key),
            Self::Multiple(keys) => keys,
        }
    }
    fn into_vec(self) -> Vec<GroupKey> {
        match self {
            Self::Empty => vec![],
            Self::Single(key) => vec![key],
            Self::Multiple(keys) => keys,
        }
    }
}

fn estimated_group_bytes(key: &[GroupKey], aggregate_count: usize) -> u64 {
    let key_bytes = key
        .iter()
        .map(|value| match value {
            GroupKey::Binary(value) => value.len() as u64,
            GroupKey::Utf8(value) => value.len() as u64,
            GroupKey::Null => 0,
            GroupKey::Bool(_) => 1,
            GroupKey::Int32(_) => 4,
            GroupKey::Int64(_) | GroupKey::UInt64(_) | GroupKey::Float64Bits(_) => 8,
            GroupKey::Decimal128(_, _) => 17,
        })
        .sum::<u64>();
    let fixed_keys = u64::try_from(key.len())
        .unwrap_or(u64::MAX)
        .saturating_mul(std::mem::size_of::<GroupKey>() as u64);
    let accumulators = u64::try_from(aggregate_count)
        .unwrap_or(u64::MAX)
        .saturating_mul(std::mem::size_of::<Accumulator>() as u64);
    HASH_ENTRY_OVERHEAD_BYTES
        .saturating_add(VECTOR_OVERHEAD_BYTES.saturating_mul(2))
        .saturating_add(fixed_keys)
        .saturating_add(key_bytes)
        .saturating_add(accumulators)
}

fn distinct_value_is_new(state: &AggregateState, value: &AggregateValue) -> bool {
    if let AggregateState::MomentsDistinct(state) = state {
        return !matches!(value, AggregateValue::Null) && !state.values.contains(value);
    }
    if let AggregateState::Exact {
        distinct: Some(values),
        ..
    } = state
    {
        return !values.contains(value);
    }
    !matches!(value, AggregateValue::Null)
        && matches!(
            state,
            AggregateState::CountDistinct(values)
            | AggregateState::IntegerSumDistinct(values)
            | AggregateState::SumDistinct(values)
            | AggregateState::AvgDistinct(values)
            if !values.contains(value)
        )
}

fn array_agg_pair_bytes(order_keys: &[AggregateValue], value: &AggregateValue) -> u64 {
    let string_bytes = order_keys
        .iter()
        .chain(std::iter::once(value))
        .map(|value| match value {
            AggregateValue::Utf8(value) => value.capacity() as u64,
            _ => 0,
        })
        .sum::<u64>();
    // Four slots cover outer and per-row key Vec growth, including their first
    // allocations. String capacities are charged separately for every key and
    // the value.
    (std::mem::size_of::<(Vec<AggregateValue>, AggregateValue)>() as u64)
        .saturating_mul(4)
        .saturating_add(
            (order_keys.len() as u64)
                .saturating_mul(std::mem::size_of::<AggregateValue>() as u64)
                .saturating_mul(4),
        )
        .saturating_add(64)
        .saturating_add(string_bytes)
}

fn estimated_distinct_value_bytes(value: &AggregateValue) -> u64 {
    let payload = match value {
        AggregateValue::Binary(value) => value.len() as u64,
        AggregateValue::Utf8(value) => value.len() as u64,
        AggregateValue::Null => 0,
        AggregateValue::Bool(_) => 1,
        AggregateValue::Int32(_) => 4,
        AggregateValue::Int64(_) | AggregateValue::UInt64(_) | AggregateValue::Float64Bits(_) => 8,
        AggregateValue::Decimal128(_, _) => 17,
    };
    DISTINCT_ENTRY_OVERHEAD_BYTES
        .saturating_add(std::mem::size_of::<AggregateValue>() as u64)
        .saturating_add(payload)
}

impl From<GroupKey> for AggregateValue {
    fn from(value: GroupKey) -> Self {
        match value {
            GroupKey::Null => Self::Null,
            GroupKey::Bool(value) => Self::Bool(value),
            GroupKey::Int32(value) => Self::Int32(value),
            GroupKey::Int64(value) => Self::Int64(value),
            GroupKey::UInt64(value) => Self::UInt64(value),
            GroupKey::Decimal128(value, scale) => Self::Decimal128(value, scale),
            GroupKey::Binary(value) => Self::Binary(value.to_vec()),
            GroupKey::Utf8(value) => Self::Utf8(value.to_string()),
            GroupKey::Float64Bits(value) => Self::Float64Bits(value),
        }
    }
}

fn extract_key(arr: &ArrayRef, row: usize) -> GroupKey {
    if arr.is_null(row) {
        return GroupKey::Null;
    }
    match arr.data_type() {
        DataType::Boolean => GroupKey::Bool(
            arr.as_any()
                .downcast_ref::<BooleanArray>()
                .unwrap()
                .value(row),
        ),
        DataType::Int32 => GroupKey::Int32(arr.as_primitive::<Int32Type>().value(row)),
        DataType::Int64 => GroupKey::Int64(arr.as_primitive::<Int64Type>().value(row)),
        DataType::UInt64 => GroupKey::UInt64(
            arr.as_primitive::<arrow::datatypes::UInt64Type>()
                .value(row),
        ),
        DataType::Decimal128(_, scale) => GroupKey::Decimal128(
            arr.as_primitive::<arrow::datatypes::Decimal128Type>()
                .value(row),
            *scale,
        ),
        DataType::Date32 => GroupKey::Int32(
            arr.as_primitive::<arrow::datatypes::Date32Type>()
                .value(row),
        ),
        DataType::Date64 => GroupKey::Int64(
            arr.as_primitive::<arrow::datatypes::Date64Type>()
                .value(row),
        ),
        DataType::Timestamp(unit, _) => GroupKey::Int64(match unit {
            arrow::datatypes::TimeUnit::Second => arr
                .as_primitive::<arrow::datatypes::TimestampSecondType>()
                .value(row),
            arrow::datatypes::TimeUnit::Millisecond => arr
                .as_primitive::<arrow::datatypes::TimestampMillisecondType>()
                .value(row),
            arrow::datatypes::TimeUnit::Microsecond => arr
                .as_primitive::<arrow::datatypes::TimestampMicrosecondType>()
                .value(row),
            arrow::datatypes::TimeUnit::Nanosecond => arr
                .as_primitive::<arrow::datatypes::TimestampNanosecondType>()
                .value(row),
        }),
        DataType::Float64 => {
            let value = arr.as_primitive::<Float64Type>().value(row);
            GroupKey::Float64Bits(if value == 0.0 {
                0
            } else if value.is_nan() {
                f64::NAN.to_bits()
            } else {
                value.to_bits()
            })
        }
        DataType::Binary => GroupKey::Binary(Arc::from(arr.as_binary::<i32>().value(row))),
        DataType::Utf8 => GroupKey::Utf8(Arc::from(arr.as_string::<i32>().value(row))),
        DataType::LargeUtf8 => GroupKey::Utf8(Arc::from(arr.as_string::<i64>().value(row))),
        DataType::Utf8View => GroupKey::Utf8(Arc::from(
            arr.as_any()
                .downcast_ref::<StringViewArray>()
                .expect("Utf8View array must be a StringViewArray")
                .value(row),
        )),
        DataType::Dictionary(key_type, _) if key_type.as_ref() == &DataType::Int32 => {
            let dictionary = arr
                .as_any()
                .downcast_ref::<Int32DictionaryArray>()
                .expect("dictionary key type must match schema");
            let index = dictionary.keys().value(row) as usize;
            extract_key(&dictionary.values().clone(), index)
        }
        // Complex values cannot use the primitive GroupKey variants.  Keep a
        // canonical, type-tagged representation so COUNT(DISTINCT list/map/
        // row) compares values rather than Arrow's physical offsets and
        // buffers.  The previous debug representation included those offsets,
        // so equal nested values in different batches could be counted twice.
        _ => GroupKey::Utf8(Arc::from(
            crate::distinct::complex_value_key(arr, row)
                .unwrap_or_else(|_| format!("{:?}", arr.slice(row, 1))),
        )),
    }
}

fn approx_most_frequent_key(arr: &ArrayRef, row: usize) -> AggregateValue {
    match AggregateValue::from(extract_key(arr, row)) {
        AggregateValue::Int32(value) => AggregateValue::Int64(i64::from(value)),
        value => value,
    }
}

fn extract_utf8_value(arr: &ArrayRef, row: usize) -> Result<String> {
    match arr.data_type() {
        DataType::Utf8 => Ok(arr.as_string::<i32>().value(row).to_owned()),
        DataType::LargeUtf8 => Ok(arr.as_string::<i64>().value(row).to_owned()),
        DataType::Utf8View => Ok(arr
            .as_any()
            .downcast_ref::<StringViewArray>()
            .ok_or_else(|| exec_err("Utf8View array must be a StringViewArray"))?
            .value(row)
            .to_owned()),
        DataType::Dictionary(key_type, _) if key_type.as_ref() == &DataType::Int32 => {
            let dictionary = arr
                .as_any()
                .downcast_ref::<Int32DictionaryArray>()
                .ok_or_else(|| exec_err("dictionary key type must match schema"))?;
            let index = dictionary.keys().value(row) as usize;
            extract_utf8_value(&dictionary.values().clone(), index)
        }
        _ => Err(exec_err("UTF-8 aggregate input type mismatch")),
    }
}

/// The type a group key has once it leaves an operator: a dictionary-encoded
/// column's value type, everything else itself.
pub fn exchanged_group_key_type(data_type: &DataType) -> DataType {
    execution_data_type(data_type)
}

fn logical_data_type(data_type: &DataType) -> &DataType {
    match data_type {
        DataType::Dictionary(_, value_type) => value_type.as_ref(),
        _ => data_type,
    }
}

/// Arrow's UTF-8 view is an execution representation; aggregate results keep
/// the engine's stable logical UTF-8 schema after the view-backed scan.
fn execution_data_type(data_type: &DataType) -> DataType {
    match logical_data_type(data_type) {
        DataType::Utf8View => DataType::Utf8,
        other => other.clone(),
    }
}

fn supported_group_key_type(data_type: &DataType) -> bool {
    if data_type == &DataType::Binary {
        return true;
    }
    matches!(
        logical_data_type(data_type),
        DataType::Null
            | DataType::Boolean
            | DataType::Int32
            | DataType::Int64
            | DataType::UInt64
            | DataType::Decimal128(_, _)
            | DataType::Date32
            | DataType::Date64
            | DataType::Timestamp(_, _)
            | DataType::Float64
            | DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
    ) && match data_type {
        DataType::Dictionary(key, _) => matches!(key.as_ref(), DataType::Int32),
        _ => true,
    }
}

fn extract_f64(arr: &ArrayRef, row: usize) -> Result<f64> {
    let value = match arr.data_type() {
        DataType::Float64 => arr.as_primitive::<Float64Type>().value(row),
        DataType::Float32 => arr
            .as_primitive::<arrow::datatypes::Float32Type>()
            .value(row) as f64,
        DataType::Int64 => arr.as_primitive::<Int64Type>().value(row) as f64,
        DataType::Int32 => arr.as_primitive::<Int32Type>().value(row) as f64,
        DataType::UInt64 => arr
            .as_primitive::<arrow::datatypes::UInt64Type>()
            .value(row) as f64,
        DataType::Decimal128(_, scale) => {
            let v = arr
                .as_any()
                .downcast_ref::<arrow::array::Decimal128Array>()
                .expect("Decimal128")
                .value(row);
            v as f64 / 10f64.powi(*scale as i32)
        }
        _ => {
            return Err(exec_err(format!(
                "expected numeric aggregate input, got {}",
                arr.data_type()
            )));
        }
    };
    Ok(value)
}

/// Temporal aggregate inputs fold as their exact integer representations.
/// MIN and MAX recover the date or timestamp type from the output schema.
fn day_numbers(array: &ArrayRef) -> Result<ArrayRef> {
    Ok(match array.data_type() {
        DataType::Date32 => arrow::compute::cast(array, &DataType::Int32)?,
        DataType::Timestamp(_, _) => arrow::compute::cast(array, &DataType::Int64)?,
        _ => Arc::clone(array),
    })
}

fn is_numeric_type(data_type: &DataType) -> bool {
    matches!(
        data_type,
        DataType::Float32
            | DataType::Float64
            | DataType::Int32
            | DataType::Int64
            | DataType::UInt64
            | DataType::Decimal128(_, _)
    )
}

fn build_group_column(
    entries: &[(Vec<GroupKey>, Vec<Accumulator>)],
    group_index: usize,
    data_type: &DataType,
) -> Result<ArrayRef> {
    let keys = entries
        .iter()
        .map(|(keys, _)| AggregateValue::from(keys[group_index].clone()))
        .collect::<Vec<_>>();
    aggregate_key_column(&keys, data_type)
}

/// Reconstruct exact typed grouping keys, including empty and all-NULL columns.
pub fn aggregate_key_column(keys: &[AggregateValue], data_type: &DataType) -> Result<ArrayRef> {
    macro_rules! values {
        ($variant:ident) => {
            keys.iter()
                .map(|key| match key {
                    AggregateValue::$variant(value) => Some(*value),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
    }
    let result: ArrayRef = match data_type {
        DataType::Null => arrow::array::new_null_array(data_type, keys.len()),
        DataType::Boolean => Arc::new(BooleanArray::from(values!(Bool))),
        DataType::Int32 => Arc::new(Int32Array::from(values!(Int32))),
        DataType::Int64 => Arc::new(Int64Array::from(values!(Int64))),
        DataType::UInt64 => Arc::new(UInt64Array::from(values!(UInt64))),
        DataType::Decimal128(precision, scale) => {
            let values = keys
                .iter()
                .map(|key| match key {
                    AggregateValue::Decimal128(value, _) => Some(*value),
                    _ => None,
                })
                .collect::<Vec<_>>();
            let array = arrow::array::Decimal128Array::from(values)
                .with_precision_and_scale(*precision, *scale)?;
            array.validate_decimal_precision(*precision)?;
            Arc::new(array)
        }
        DataType::Date32 => arrow::compute::cast(&Int32Array::from(values!(Int32)), data_type)?,
        DataType::Date64 | DataType::Timestamp(_, _) => {
            arrow::compute::cast(&Int64Array::from(values!(Int64)), data_type)?
        }
        DataType::Float64 => Arc::new(Float64Array::from(
            keys.iter()
                .map(|key| match key {
                    AggregateValue::Float64Bits(bits) => Some(f64::from_bits(*bits)),
                    _ => None,
                })
                .collect::<Vec<_>>(),
        )),
        DataType::Binary => Arc::new(
            keys.iter()
                .map(|key| match key {
                    AggregateValue::Binary(bytes) => Ok(Some(bytes.as_slice())),
                    AggregateValue::Null => Ok(None),
                    _ => Err(exec_err("expected binary grouping key")),
                })
                .collect::<Result<arrow::array::BinaryArray>>()?,
        ),
        DataType::Utf8 => Arc::new(StringArray::from(
            keys.iter()
                .map(|key| match key {
                    AggregateValue::Utf8(value) => Some(value.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>(),
        )),
        DataType::LargeUtf8 => Arc::new(arrow::array::LargeStringArray::from(
            keys.iter()
                .map(|key| match key {
                    AggregateValue::Utf8(value) => Some(value.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>(),
        )),
        _ => {
            return Err(exec_err(format!(
                "unsupported aggregate group type {data_type}"
            )));
        }
    };
    Ok(result)
}

pub(crate) fn exec_err(msg: impl Into<String>) -> KaveonError {
    KaveonError::Execution(msg.into())
}

#[cfg(test)]
mod tests {
    #[test]
    fn binary_keys_round_trip_arbitrary_bytes_and_do_not_alias_text() {
        let keys = vec![
            AggregateValue::Binary(vec![0, 255, 0, 128]),
            AggregateValue::Binary(vec![]),
            AggregateValue::Null,
            AggregateValue::Utf8(String::new()),
        ];
        let bytes = encode_group_keys(&keys).unwrap();
        assert_eq!(decode_group_keys(&bytes).unwrap(), keys);
        assert_ne!(keys[1], keys[3]);
        let values: DistinctSet = keys
            .into_iter()
            .filter(|key| !matches!(key, AggregateValue::Null))
            .collect();
        assert_eq!(
            decode_distinct_values(&encode_distinct_values(&values).unwrap()).unwrap(),
            values
        );
    }

    use super::*;

    #[test]
    fn preserved_float_sum_input_order_keeps_rowwise_order_across_batches() {
        let schema = Arc::new(Schema::new(vec![Field::new(
            "amount",
            DataType::Float64,
            false,
        )]));
        let first = RecordBatch::try_new(
            schema.clone(),
            vec![Arc::new(Float64Array::from(vec![1.0e16, 1.0]))],
        )
        .unwrap();
        let second = RecordBatch::try_new(
            schema.clone(),
            vec![Arc::new(Float64Array::from(vec![-1.0e16, 1.0]))],
        )
        .unwrap();
        let input = || {
            Box::new(Input {
                schema: Arc::clone(&schema),
                batches: VecDeque::from([first.clone(), second.clone()]),
            }) as Box<dyn BatchOperator>
        };
        let aggregates = || vec![AggExpr::new(AggFunc::Sum, "amount")];

        let mut batched = HashAggregate::new(input(), vec![], aggregates()).unwrap();
        let batched_sum = batched
            .next_batch()
            .unwrap()
            .unwrap()
            .column(0)
            .as_primitive::<Float64Type>()
            .value(0);
        assert_eq!(batched_sum, 0.0);

        let mut ordered = HashAggregate::new(input(), vec![], aggregates())
            .unwrap()
            .with_preserved_float_sum_input_order();
        let ordered_sum = ordered
            .next_batch()
            .unwrap()
            .unwrap()
            .column(0)
            .as_primitive::<Float64Type>()
            .value(0);
        assert_eq!(ordered_sum, 1.0);
    }

    #[test]
    fn interval_partial_rounding_and_wire_validation() {
        for (months, unit) in [(true, 1_i128), (false, 1000)] {
            let total = |sum, count| IntervalTotal {
                months,
                average: true,
                sum: sum * unit,
                count,
            };
            assert_eq!(total(0, 0).result().unwrap(), None);
            for (left, right, expected) in [(1, 2, 2), (-1, -2, -1), (0, -1, 0), (0, 1, 1)] {
                let mut merged = total(left, 1);
                merged.merge(&total(right, 1)).unwrap();
                assert_eq!(merged.result().unwrap(), Some((expected * unit) as i64));
            }
            let mut merged = total(2, 2);
            merged.merge(&total(8, 1)).unwrap();
            assert_eq!(merged.result().unwrap(), Some((3 * unit) as i64));
            let sum = IntervalTotal {
                average: false,
                ..merged
            };
            assert!(merged.merge(&sum).is_err());
            assert!(
                merged
                    .merge(&IntervalTotal {
                        months: !months,
                        ..merged
                    })
                    .is_err()
            );
            assert_eq!(sum.result().unwrap(), Some((10 * unit) as i64));
            let states = vec![
                AggregateState::Interval(merged),
                AggregateState::Interval(sum),
            ];
            let mut bytes = Vec::new();
            compact_state::encode_into(&states, &mut bytes).unwrap();
            assert_eq!(compact_state::decode(&bytes).unwrap(), states);
            assert_eq!(
                decode_aggregate_states(&encode_aggregate_states(&states).unwrap()).unwrap(),
                states
            );
            assert!(IntervalTotal::decode(merged.tag(), &merged.encode()[..23]).is_err());
            assert!(IntervalTotal::decode(merged.tag(), &total(1, 0).encode()).is_err());
        }
    }

    #[test]
    fn multimap_partials_retain_duplicate_keys_null_values_and_order() {
        use AggregateValue::{Int32, Null};
        let left = MultimapAgg(vec![(Int32(1), Int32(3)), (Int32(1), Null)]);
        let right = MultimapAgg(vec![(Int32(1), Int32(2))]);
        let payload = left.encode().unwrap();
        assert!(MultimapAgg::decode(&payload[..payload.len() - 1]).is_err());
        assert!(MultimapAgg::decode(&encode_group_keys(&[Null, Int32(2)]).unwrap()).is_err());
        let state = AggregateState::MultimapAgg(left);
        let mut bytes = Vec::new();
        compact_state::encode_into(std::slice::from_ref(&state), &mut bytes).unwrap();
        let mut restored = compact_state::decode(&bytes).unwrap().remove(0);
        assert_eq!(restored, state);
        restored.merge(&AggregateState::MultimapAgg(right)).unwrap();
        assert_eq!(
            restored,
            AggregateState::MultimapAgg(MultimapAgg(vec![
                (Int32(1), Int32(3)),
                (Int32(1), Null),
                (Int32(1), Int32(2))
            ]))
        );
    }

    #[test]
    fn map_partials_preserve_null_values_charge_new_keys_and_validate_wire() {
        use AggregateValue::{Int32, Null, Utf8};
        let mut left = MapAgg::default();
        left.0.insert(Int32(1), Null);
        let mut right = MapAgg::default();
        right.0.insert(Int32(1), Utf8("ignored".into()));
        right.0.insert(Int32(2), Utf8("second".into()));
        let growth = right.growth_over(Some(&left));
        assert!(growth > 0 && growth < right.growth_over(None));
        let before = left.growth_over(None);
        left.merge(&right);
        assert_eq!(left.growth_over(None), before + growth);
        assert_eq!(left.0[&Int32(1)], Null);
        assert_eq!(right.growth_over(Some(&left)), 0);
        let payload = left.encode().unwrap();
        assert!(MapAgg::decode(&payload[..payload.len() - 1]).is_err());
        assert!(MapAgg::decode(&[payload.clone(), payload].concat()).is_err());
        assert!(MapAgg::decode(&encode_group_keys(&[Null, Int32(1)]).unwrap()).is_err());
        let states = vec![AggregateState::MapAgg(left)];
        let mut bytes = Vec::new();
        compact_state::encode_into(&states, &mut bytes).unwrap();
        assert_eq!(compact_state::decode(&bytes).unwrap(), states);
        assert_eq!(
            decode_aggregate_states(&encode_aggregate_states(&states).unwrap()).unwrap(),
            states
        );
    }

    #[test]
    fn histogram_partials_combine_duplicate_keys_and_reject_invalid_payloads() {
        let mut state = Histogram::default();
        let key = AggregateValue::Utf8("east".into());
        let mut reservations = ReservationSlab::default();
        for _ in 0..20 {
            state.add(key.clone(), 1, None, &mut reservations).unwrap();
            state
                .add(AggregateValue::Null, 1, None, &mut reservations)
                .unwrap();
        }
        assert_eq!(state.0.len(), 1);
        let encoded = state.encode().unwrap();
        assert!(Histogram::decode(&encoded[..encoded.len() - 1]).is_err());
        assert!(Histogram::decode(&[encoded.clone(), encoded].concat()).is_err());
        let states = vec![AggregateState::Histogram(state)];
        let mut bytes = Vec::new();
        compact_state::encode_into(&states, &mut bytes).unwrap();
        let restored = compact_state::decode(&bytes).unwrap();
        assert_eq!(restored, states);
        let mut merged =
            decode_aggregate_states(&encode_aggregate_states(&states).unwrap()).unwrap();
        merged[0].merge(&restored[0]).unwrap();
        let AggregateState::Histogram(h) = &mut merged[0] else {
            panic!()
        };
        assert_eq!(h.pairs(), vec![(key.clone(), 40)]);
        assert!(h.add(key, i64::MAX, None, &mut reservations).is_err());
    }

    #[test]
    fn approx_most_frequent_is_bounded_and_round_trips_both_state_wires() {
        let config = kaveon_core::ApproxMostFrequentConfig {
            buckets: 2,
            capacity: 3,
        };
        let mut state = ApproxMostFrequent::new(config);
        let mut reservations = ReservationSlab::default();
        for (key, count) in [("a", 5), ("b", 3), ("c", 2), ("d", 1)] {
            state
                .offer(
                    AggregateValue::Utf8(key.into()),
                    count,
                    None,
                    &mut reservations,
                )
                .unwrap();
        }
        assert_eq!(state.counters.len(), 3);
        assert_eq!(
            state.pairs(),
            vec![
                (AggregateValue::Utf8("a".into()), AggregateValue::Int64(5)),
                (AggregateValue::Utf8("b".into()), AggregateValue::Int64(3)),
            ]
        );

        let encoded = state.encode().unwrap();
        assert_eq!(ApproxMostFrequent::decode(&encoded).unwrap(), state);
        assert!(ApproxMostFrequent::decode(&encoded[..encoded.len() - 1]).is_err());

        let states = vec![AggregateState::ApproxMostFrequent(state)];
        let mut compact = Vec::new();
        compact_state::encode_into(&states, &mut compact).unwrap();
        assert_eq!(compact_state::decode(&compact).unwrap(), states);
        assert_eq!(
            decode_aggregate_states(&encode_aggregate_states(&states).unwrap()).unwrap(),
            states
        );
    }

    #[test]
    fn approx_most_frequent_executes_to_a_typed_map() {
        let batch = RecordBatch::try_from_iter(vec![(
            "value",
            Arc::new(Int32Array::from(vec![1, 1, 1, 2, 2, 3])) as ArrayRef,
        )])
        .unwrap();
        let mut aggregate = HashAggregate::new(
            Box::new(Input::new(batch)),
            Vec::new(),
            vec![AggExpr::approx_most_frequent(
                "value",
                kaveon_core::ApproxMostFrequentConfig {
                    buckets: 2,
                    capacity: 4,
                },
            )],
        )
        .unwrap();
        let output = aggregate.next_batch().unwrap().unwrap();
        let output_schema = output.schema();
        let DataType::Map(entry, false) = output_schema.field(0).data_type() else {
            panic!("expected a map result");
        };
        let DataType::Struct(fields) = entry.data_type() else {
            panic!("expected map entries to use a struct");
        };
        assert_eq!(fields[0].data_type(), &DataType::Int64);
        assert_eq!(fields[1].data_type(), &DataType::Int64);
        let map = output
            .column(0)
            .as_any()
            .downcast_ref::<arrow::array::MapArray>()
            .expect("expected map output array");
        let entries = map.value(0);
        let entries = entries
            .as_any()
            .downcast_ref::<arrow::array::StructArray>()
            .unwrap();
        assert_eq!(
            entries.column(0).as_primitive::<Int64Type>().values(),
            &[1, 2]
        );
        assert_eq!(
            entries.column(1).as_primitive::<Int64Type>().values(),
            &[3, 2]
        );
    }

    #[test]
    fn arbitrary_merges_valid_values_before_nulls_in_either_order() {
        let mut missing = KeyedExtreme::new(true, &DataType::Int32);
        missing.pair = [AggregateValue::Bool(false), AggregateValue::Null];
        let mut present = missing.clone();
        present.pair = [AggregateValue::Bool(true), AggregateValue::Int32(42)];
        let states = vec![
            AggregateState::Keyed(missing),
            AggregateState::Keyed(present),
            AggregateState::Keyed(KeyedExtreme::new(true, &DataType::Null)),
        ];
        let mut bytes = Vec::new();
        compact_state::encode_into(&states, &mut bytes).unwrap();
        let restored = compact_state::decode(&bytes).unwrap();
        assert_eq!(states, restored);
        for (a, b) in [(0, 1), (1, 0)] {
            let mut merged = restored[a].clone();
            merged.merge(&restored[b]).unwrap();
            assert_eq!(merged, states[1]);
        }
    }

    #[test]
    fn keyed_extrema_merge_preserves_null_winner_and_exact_keys() {
        for max in [false, true] {
            let mut first = KeyedExtreme::new(max, &DataType::Utf8);
            let mut second = first.clone();
            let base = 1_i64 << 55;
            first.pair = [
                AggregateValue::Int64(base),
                AggregateValue::Utf8("first".into()),
            ];
            second.pair = [AggregateValue::Int64(base + 1), AggregateValue::Null];
            let states = vec![AggregateState::Keyed(first), AggregateState::Keyed(second)];
            let mut bytes = Vec::new();
            compact_state::encode_into(&states, &mut bytes).unwrap();
            let restored = compact_state::decode(&bytes).unwrap();
            assert_eq!(restored, states);
            assert_eq!(
                decode_aggregate_states(&encode_aggregate_states(&states).unwrap()).unwrap(),
                states
            );
            for (a, b) in [(0, 1), (1, 0)] {
                let mut combined = restored[a].clone();
                combined.merge(&restored[b]).unwrap();
                assert_eq!(
                    combined.utf8_result().unwrap(),
                    (!max).then(|| "first".into())
                );
            }
        }
        assert!(KeyedExtreme::decode(&[0; 3], STATE_MIN_BY).is_err());
    }

    #[test]
    fn statistical_partials_merge_with_different_means_and_empty_partitions() {
        let values: ArrayRef = Arc::new(Float64Array::from(vec![1., 2., 3., 4.]));
        let pair: ArrayRef = Arc::new(arrow::array::StructArray::from(vec![
            (
                Arc::new(Field::new("x", DataType::Float64, true)),
                values.clone(),
            ),
            (
                Arc::new(Field::new("y", DataType::Float64, true)),
                Arc::new(Float64Array::from(vec![4., 3., 2., 1.])) as ArrayRef,
            ),
        ]));
        let mut states = Vec::new();
        for (func, arr, expected) in [
            (AggFunc::CovarPop, &pair, -1.25),
            (AggFunc::CovarSamp, &pair, -5. / 3.),
            (AggFunc::Corr, &pair, -1.),
            (AggFunc::GeometricMean, &values, 24_f64.powf(0.25)),
            (AggFunc::Skewness, &values, 0.),
            (AggFunc::Kurtosis, &values, -1.2),
        ] {
            let mut left = DistributionState::new(func);
            let mut right = left.clone();
            let empty = left.clone();
            for row in 0..4 {
                let target = if row == 0 { &mut left } else { &mut right };
                target.add_row(arr, row).unwrap();
            }
            let mut reversed = right.clone();
            reversed.merge(&left).unwrap();
            left.merge(&empty).unwrap();
            left.merge(&right).unwrap();
            for state in [left, reversed] {
                assert!((state.result().unwrap() - expected).abs() < 1e-12);
                let bytes = state.encode();
                assert!(DistributionState::decode(state.tag(), &bytes[..bytes.len() - 1]).is_err());
                states.push(AggregateState::Distribution(state));
            }
        }
        let mut compact = Vec::new();
        compact_state::encode_into(&states, &mut compact).unwrap();
        assert_eq!(compact_state::decode(&compact).unwrap(), states);
        assert_eq!(
            decode_aggregate_states(&encode_aggregate_states(&states).unwrap()).unwrap(),
            states
        );
        let mut mixed = states[0].clone();
        assert!(mixed.merge(&states[2]).is_err());
    }

    #[test]
    fn regression_merges_constant_partitions_without_losing_covariance() {
        for intercept in [false, true] {
            let empty = RegressionState {
                intercept,
                ..Default::default()
            };
            let mut left = empty.clone();
            let mut right = empty.clone();
            for _ in 0..3 {
                left.add(1.0, 5.0).unwrap();
            }
            right.add(3.0, 9.0).unwrap();
            assert_eq!(left.result(), None);
            assert_eq!(right.result(), None);
            let states = vec![
                AggregateState::Regression(left),
                AggregateState::Regression(right),
                AggregateState::Regression(empty),
            ];
            let mut bytes = Vec::new();
            compact_state::encode_into(&states, &mut bytes).unwrap();
            let restored = compact_state::decode(&bytes).unwrap();
            assert_eq!(restored, states);
            assert_eq!(
                decode_aggregate_states(&encode_aggregate_states(&states).unwrap()).unwrap(),
                states
            );
            let mut combined = restored[2].clone();
            for part in &restored {
                combined.merge(part).unwrap();
            }
            assert_eq!(
                combined.numeric_result().unwrap(),
                Some(if intercept { 3.0 } else { 2.0 })
            );
        }
        assert!(RegressionState::decode(&[0; 39], false).is_err());
    }

    #[test]
    fn bitwise_partial_states_keep_high_bits_and_empty_identity() {
        let a = i64::MIN | 13;
        let b = i64::MIN | 6;
        for (func, expected) in [
            (AggFunc::BitwiseAnd, a & b),
            (AggFunc::BitwiseOr, a | b),
            (AggFunc::BitwiseXor, a ^ b),
        ] {
            let expr = AggExpr::new(func, "bits");
            let mut left = AggregateState::new(&expr);
            let empty = left.clone();
            assert_eq!(left.integer_result().unwrap(), None);
            left.update_integer(a).unwrap();
            let mut right = empty.clone();
            right.update_integer(b).unwrap();
            let states = vec![left, right, empty];
            let restored =
                decode_aggregate_states(&encode_aggregate_states(&states).unwrap()).unwrap();
            assert_eq!(restored, states);
            let mut merged = restored[2].clone();
            for state in &restored {
                merged.merge(state).unwrap();
            }
            assert_eq!(merged.integer_result().unwrap(), Some(i128::from(expected)));
        }
    }

    #[test]
    fn bitwise_aggregates_ignore_nulls_and_preserve_empty_input_nulls() {
        for values in [vec![Some(13_i16), None, Some(6)], vec![None], vec![]] {
            let present = values.iter().any(Option::is_some);
            let batch = RecordBatch::try_from_iter(vec![(
                "bits",
                Arc::new(arrow::array::Int16Array::from(values)) as ArrayRef,
            )])
            .unwrap();
            let mut operator = HashAggregate::new(
                Box::new(Input::new(batch)),
                vec![],
                [AggFunc::BitwiseAnd, AggFunc::BitwiseOr, AggFunc::BitwiseXor]
                    .into_iter()
                    .map(|f| AggExpr::new(f, "bits"))
                    .collect(),
            )
            .unwrap();
            let result = operator.next_batch().unwrap().unwrap();
            for (col, expected) in [4_i64, 15, 11].into_iter().enumerate() {
                let out = result.column(col).as_primitive::<Int64Type>();
                assert_eq!(
                    out.iter().collect::<Vec<_>>(),
                    vec![present.then_some(expected)]
                );
            }
        }
    }

    #[test]
    fn boolean_aggregates_ignore_nulls_and_preserve_empty_input_nulls() {
        let schema = Arc::new(Schema::new(vec![Field::new(
            "active",
            DataType::Boolean,
            true,
        )]));
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![Arc::new(arrow::array::BooleanArray::from(vec![
                Some(true),
                Some(false),
                None,
            ]))],
        )
        .unwrap();
        let mut operator = HashAggregate::new(
            Box::new(Input::new(batch)),
            vec![],
            vec![
                AggExpr::new(AggFunc::BoolAnd, "active"),
                AggExpr::new(AggFunc::BoolOr, "active"),
            ],
        )
        .unwrap();
        let result = operator.next_batch().unwrap().unwrap();
        assert!(!result.column(0).as_boolean().value(0));
        assert!(result.column(1).as_boolean().value(0));

        for values in [vec![None, None], vec![]] {
            let empty_or_null = RecordBatch::try_new(
                schema.clone(),
                vec![Arc::new(arrow::array::BooleanArray::from(values))],
            )
            .unwrap();
            let mut operator = HashAggregate::new(
                Box::new(Input::new(empty_or_null)),
                vec![],
                vec![
                    AggExpr::new(AggFunc::BoolAnd, "active"),
                    AggExpr::new(AggFunc::BoolOr, "active"),
                ],
            )
            .unwrap();
            let result = operator.next_batch().unwrap().unwrap();
            assert!(result.column(0).is_null(0));
            assert!(result.column(1).is_null(0));
        }
    }

    #[test]
    fn dense_count_sum_reuses_occupied_slots_and_keeps_sparse_and_null_groups_exact() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("bucket", DataType::Int64, true),
            Field::new("amount", DataType::Int64, true),
        ]));
        // On this first short batch, key 100 is outside the dynamic dense
        // admission window and enters the sparse map. Later batches make it
        // dense-eligible; it must remain the same group rather than splitting
        // across the two representations.
        let first = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(Int64Array::from(vec![Some(100), Some(-7), None])),
                Arc::new(Int64Array::from(vec![Some(1), Some(2), None])),
            ],
        )
        .unwrap();
        let mut keys = (0..256).map(Some).collect::<Vec<_>>();
        keys.extend([Some(100), Some(-7), None]);
        let values = (1..=keys.len() as i64).map(Some).collect::<Vec<_>>();
        let second = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(Int64Array::from(keys)),
                Arc::new(Int64Array::from(values)),
            ],
        )
        .unwrap();
        let input = Input {
            schema,
            batches: VecDeque::from([first, second]),
        };
        let mut aggregate = HashAggregate::new(
            Box::new(input),
            vec!["bucket".into()],
            vec![
                AggExpr::new(AggFunc::Count, "*"),
                AggExpr::new(AggFunc::Sum, "amount"),
            ],
        )
        .unwrap();
        let output = aggregate.next_batch().unwrap().unwrap();
        assert_eq!(output.num_rows(), 258);

        let buckets = output.column(0).as_primitive::<Int64Type>();
        let counts = output.column(1).as_primitive::<Int64Type>();
        let sums = output.column(2).as_primitive::<Int64Type>();
        let mut actual = std::collections::HashMap::new();
        for row in 0..output.num_rows() {
            assert!(
                actual
                    .insert(
                        buckets.is_valid(row).then(|| buckets.value(row)),
                        (counts.value(row), sums.value(row)),
                    )
                    .is_none(),
                "duplicate group at output row {row}"
            );
        }
        assert_eq!(actual.len(), 258);
        assert_eq!(actual[&Some(100)], (3, 359));
        assert_eq!(actual[&Some(-7)], (2, 260));
        assert_eq!(actual[&None], (2, 259));
        for key in 0..256_i64 {
            if key != 100 {
                assert_eq!(actual[&Some(key)], (1, key + 1));
            }
        }
    }

    #[test]
    fn boolean_aggregate_states_round_trip_and_merge_with_empty_identity() {
        let mut and_true = AggregateState::BoolAnd(None);
        and_true.update_boolean(true).unwrap();
        let mut and_false = AggregateState::BoolAnd(None);
        and_false.update_boolean(false).unwrap();
        let mut or_false = AggregateState::BoolOr(None);
        or_false.update_boolean(false).unwrap();
        let mut or_true = AggregateState::BoolOr(None);
        or_true.update_boolean(true).unwrap();
        let mut and_empty = AggregateState::BoolAnd(None);
        and_empty.merge(&and_true).unwrap();
        and_empty.merge(&and_false).unwrap();
        let mut or_empty = AggregateState::BoolOr(None);
        or_empty.merge(&or_false).unwrap();
        or_empty.merge(&or_true).unwrap();
        assert_eq!(and_empty.boolean_result().unwrap(), Some(false));
        assert_eq!(or_empty.boolean_result().unwrap(), Some(true));

        let states = vec![and_empty, or_empty, AggregateState::BoolAnd(None)];
        assert_eq!(
            decode_aggregate_states(&encode_aggregate_states(&states).unwrap()).unwrap(),
            states
        );
        let groups = vec![GroupedAggregateState {
            group_keys: vec![],
            states: states.clone(),
        }];
        let bytes = encode_grouped_aggregate_states(&groups).unwrap();
        assert_eq!(decode_grouped_aggregate_states(&bytes).unwrap(), groups);
        assert_eq!(
            finalize_grouped_aggregate_states(&groups).unwrap()[0].values,
            vec![
                FinalAggregateValue::Boolean(Some(false)),
                FinalAggregateValue::Boolean(Some(true)),
                FinalAggregateValue::Boolean(None),
            ]
        );
    }

    #[test]
    fn unordered_string_agg_omits_nulls_and_merges_literal_separator_state() {
        let mut first = AggExpr::new(AggFunc::StringAgg, "name");
        first.delimiter = Some(",".into());
        let mut left = AggregateState::new(&first);
        left.update_utf8("alpha").unwrap();
        let mut right = AggregateState::new(&first);
        right.update_utf8("beta").unwrap();
        right.update_utf8("gamma").unwrap();
        left.merge(&right).unwrap();
        assert_eq!(
            left.utf8_result().unwrap().as_deref(),
            Some("alpha,beta,gamma")
        );
        let encoded = encode_aggregate_states(&[left.clone()]).unwrap();
        let decoded = decode_aggregate_states(&encoded).unwrap();
        assert_eq!(decoded, vec![left]);
        let groups = vec![GroupedAggregateState {
            group_keys: vec![],
            states: decoded,
        }];
        let finalized = finalize_grouped_aggregate_states(&groups).unwrap();
        assert_eq!(
            finalized[0].values,
            vec![FinalAggregateValue::Utf8(Some("alpha,beta,gamma".into()))]
        );
    }

    #[test]
    fn ordered_string_agg_sorts_across_partial_merges_and_round_trips() {
        let mut expr = AggExpr::new(AggFunc::StringAgg, "name");
        expr.delimiter = Some("|".into());
        expr.string_agg_order_desc = Some(false);
        let mut left = AggregateState::new(&expr);
        left.update_utf8("zulu").unwrap();
        left.update_utf8("alpha").unwrap();
        let mut right = AggregateState::new(&expr);
        right.update_utf8("mike").unwrap();
        right.update_utf8("bravo").unwrap();
        left.merge(&right).unwrap();
        assert_eq!(
            left.utf8_result().unwrap().as_deref(),
            Some("alpha|bravo|mike|zulu")
        );
        let encoded = encode_aggregate_states(&[left.clone()]).unwrap();
        assert_eq!(decode_aggregate_states(&encoded).unwrap(), vec![left]);

        expr.string_agg_order_desc = Some(true);
        let mut descending = AggregateState::new(&expr);
        descending.update_utf8("alpha").unwrap();
        descending.update_utf8("zulu").unwrap();
        assert_eq!(
            descending.utf8_result().unwrap().as_deref(),
            Some("zulu|alpha")
        );
    }

    #[test]
    fn ordered_array_agg_preserves_nulls_and_order_keys_across_partial_state() {
        let mut expr = AggExpr::new(AggFunc::ArrayAgg, "x");
        expr.array_agg_order_by = Some(vec![("y".into(), true, false)]);
        let input_schema = Arc::new(Schema::new(vec![
            Field::new("x", DataType::Int64, true),
            Field::new("y", DataType::Int64, true),
        ]));
        assert_eq!(
            aggregate_output_types(&[expr.clone()], &input_schema).unwrap(),
            vec![DataType::List(Arc::new(Field::new(
                "item",
                DataType::Int64,
                true
            )))]
        );
        let decimal_schema = Arc::new(Schema::new(vec![
            Field::new("x", DataType::Decimal128(8, 2), true),
            Field::new("y", DataType::Decimal128(30, 0), true),
        ]));
        let mut decimal_expr = AggExpr::new(AggFunc::ArrayAgg, "x");
        decimal_expr.array_agg_order_by = Some(vec![("y".into(), true, false)]);
        let decimal_output = DataType::List(Arc::new(Field::new(
            "item",
            DataType::Decimal128(8, 2),
            true,
        )));
        assert_eq!(
            aggregate_output_types(&[decimal_expr.clone()], &decimal_schema).unwrap(),
            vec![decimal_output.clone()]
        );

        let decimal256_schema = Arc::new(Schema::new(vec![Field::new(
            "x",
            DataType::Decimal256(76, 2),
            true,
        )]));
        let decimal256_error =
            aggregate_output_types(&[AggExpr::new(AggFunc::ArrayAgg, "x")], &decimal256_schema)
                .unwrap_err()
                .to_string();
        assert!(decimal256_error.contains("ARRAY_AGG does not support values"));

        let mut left = AggregateState::new(&expr);
        left.update_array_agg(AggregateValue::Int64(2), vec![AggregateValue::Int64(2)])
            .unwrap();
        left.update_array_agg(AggregateValue::Null, vec![AggregateValue::Int64(1)])
            .unwrap();
        let mut right = AggregateState::new(&expr);
        right
            .update_array_agg(AggregateValue::Int64(2), vec![AggregateValue::Int64(3)])
            .unwrap();
        right
            .update_array_agg(AggregateValue::Int64(3), vec![AggregateValue::Int64(4)])
            .unwrap();
        left.merge(&right).unwrap();

        let groups = vec![GroupedAggregateState {
            group_keys: vec![],
            states: vec![left.clone()],
        }];
        let bytes = encode_grouped_aggregate_states(&groups).unwrap();
        let decoded = decode_grouped_aggregate_states(&bytes).unwrap();
        assert_eq!(decoded, groups);
        assert_eq!(
            finalize_grouped_aggregate_states(&decoded).unwrap()[0].values,
            vec![FinalAggregateValue::ArrayList(Some(vec![
                AggregateValue::Null,
                AggregateValue::Int64(2),
                AggregateValue::Int64(2),
                AggregateValue::Int64(3),
            ]))]
        );
        let list = array_agg_list_column(
            vec![Some(vec![
                AggregateValue::Null,
                AggregateValue::Int64(2),
                AggregateValue::Int64(3),
            ])],
            &DataType::Int64,
        )
        .unwrap();
        let list = list
            .as_any()
            .downcast_ref::<arrow::array::ListArray>()
            .unwrap();
        let values = list.value(0);
        let values = values.as_primitive::<Int64Type>();
        assert_eq!(values.null_count(), 1);
        assert_eq!(values.value(1), 2);
        assert_eq!(values.value(2), 3);

        let mut decimal_left = AggregateState::new(&decimal_expr);
        decimal_left
            .update_array_agg(
                AggregateValue::Decimal128(1_250, 2),
                vec![AggregateValue::Decimal128(9_007_199_254_740_993, 0)],
            )
            .unwrap();
        decimal_left
            .update_array_agg(
                AggregateValue::Null,
                vec![AggregateValue::Decimal128(9_007_199_254_740_992, 0)],
            )
            .unwrap();
        let mut decimal_right = AggregateState::new(&decimal_expr);
        decimal_right
            .update_array_agg(
                AggregateValue::Decimal128(-120, 2),
                vec![AggregateValue::Decimal128(-10, 0)],
            )
            .unwrap();
        decimal_right
            .update_array_agg(
                AggregateValue::Decimal128(510, 2),
                vec![AggregateValue::Decimal128(9_007_199_254_740_994, 0)],
            )
            .unwrap();
        decimal_left.merge(&decimal_right).unwrap();
        let decimal_groups = vec![GroupedAggregateState {
            group_keys: vec![],
            states: vec![decimal_left],
        }];
        let decimal_bytes = encode_grouped_aggregate_states(&decimal_groups).unwrap();
        let decimal_decoded = decode_grouped_aggregate_states(&decimal_bytes).unwrap();
        assert_eq!(decimal_decoded, decimal_groups);
        let decimal_final = finalize_grouped_aggregate_states(&decimal_decoded).unwrap();
        assert_eq!(
            decimal_final[0].values,
            vec![FinalAggregateValue::ArrayList(Some(vec![
                AggregateValue::Decimal128(-120, 2),
                AggregateValue::Null,
                AggregateValue::Decimal128(1_250, 2),
                AggregateValue::Decimal128(510, 2),
            ]))]
        );
        let decimal_list = array_agg_list_column(
            vec![match &decimal_final[0].values[0] {
                FinalAggregateValue::ArrayList(values) => values.clone(),
                other => panic!("expected decimal ARRAY_AGG result, got {other:?}"),
            }],
            &DataType::Decimal128(8, 2),
        )
        .unwrap();
        let decimal_list = decimal_list
            .as_any()
            .downcast_ref::<arrow::array::ListArray>()
            .unwrap();
        assert_eq!(decimal_list.data_type(), &decimal_output);
        let decimal_values = decimal_list.value(0);
        let decimal_values = decimal_values
            .as_any()
            .downcast_ref::<arrow::array::Decimal128Array>()
            .unwrap();
        assert_eq!(decimal_values.data_type(), &DataType::Decimal128(8, 2));
        assert_eq!(decimal_values.value(0), -120);
        assert!(decimal_values.is_null(1));
        assert_eq!(decimal_values.value(2), 1_250);
        assert_eq!(decimal_values.value(3), 510);
        let scale_error = array_agg_list_column(
            vec![Some(vec![AggregateValue::Decimal128(123, 3)])],
            &DataType::Decimal128(8, 2),
        )
        .unwrap_err()
        .to_string();
        assert!(scale_error.contains("ARRAY_AGG DECIMAL scale changed"));
    }

    #[test]
    fn array_agg_accepts_seventeen_ordering_keys_with_bounded_state_budget() {
        let order_names = (0..17)
            .map(|index| format!("sort_{index}"))
            .collect::<Vec<_>>();
        let mut fields = vec![Field::new("value", DataType::Int64, true)];
        fields.extend(
            order_names
                .iter()
                .map(|name| Field::new(name, DataType::Int64, true)),
        );
        let schema = Arc::new(Schema::new(fields));
        let mut expression = AggExpr::new(AggFunc::ArrayAgg, "value");
        expression.array_agg_order_by = Some(
            order_names
                .iter()
                .enumerate()
                .map(|(index, name)| (name.clone(), index % 2 == 0, index % 3 == 0))
                .collect(),
        );

        let output = aggregate_output_types(&[expression], &schema)
            .expect("more than 16 sort keys fit the bounded descriptor budget");
        assert_eq!(
            output,
            vec![DataType::List(Arc::new(Field::new(
                "item",
                DataType::Int64,
                true
            )))]
        );
    }

    #[test]
    fn array_agg_distinct_deduplicates_nulls_across_partial_state() {
        let mut expr = AggExpr::new(AggFunc::ArrayAgg, "x").distinct();
        expr.array_agg_order_by = Some(vec![("x".into(), true, true)]);
        let mut left = AggregateState::new(&expr);
        for value in [AggregateValue::Null, AggregateValue::Int64(2)] {
            let keys = vec![value.clone()];
            let growth = left.array_agg_update_growth(&value, &keys).unwrap();
            assert!(growth > 0);
            assert_eq!(left.update_array_agg(value, keys).unwrap(), growth);
        }
        let duplicate = AggregateValue::Int64(2);
        assert_eq!(
            left.array_agg_update_growth(&duplicate, std::slice::from_ref(&duplicate))
                .unwrap(),
            0
        );
        assert_eq!(
            left.update_array_agg(duplicate.clone(), vec![duplicate.clone()])
                .unwrap(),
            0
        );

        let mut right = AggregateState::new(&expr);
        for value in [AggregateValue::Null, AggregateValue::Int64(1)] {
            let keys = vec![value.clone()];
            right.update_array_agg(value, keys).unwrap();
        }
        left.merge(&right).unwrap();
        let groups = vec![GroupedAggregateState {
            group_keys: vec![],
            states: vec![left],
        }];
        let bytes = encode_grouped_aggregate_states(&groups).unwrap();
        let decoded = decode_grouped_aggregate_states(&bytes).unwrap();
        assert_eq!(decoded, groups);
        assert_eq!(
            finalize_grouped_aggregate_states(&decoded).unwrap()[0].values,
            vec![FinalAggregateValue::ArrayList(Some(vec![
                AggregateValue::Null,
                AggregateValue::Int64(1),
                AggregateValue::Int64(2),
            ]))]
        );
    }

    #[test]
    fn ordered_array_agg_hash_aggregate_emits_values_for_nullable_inputs() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("x", DataType::Int64, true),
            Field::new("y", DataType::Int64, true),
        ]));
        let batch = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(Int64Array::from(vec![
                    Some(2),
                    None,
                    Some(2),
                    Some(3),
                    Some(9),
                ])),
                Arc::new(Int64Array::from(vec![
                    Some(2),
                    Some(1),
                    Some(3),
                    Some(4),
                    None,
                ])),
            ],
        )
        .unwrap();
        let mut expression = AggExpr::new(AggFunc::ArrayAgg, "x");
        expression.array_agg_order_by = Some(vec![("y".to_owned(), true, false)]);
        let mut aggregate =
            HashAggregate::new(Box::new(Input::new(batch)), vec![], vec![expression]).unwrap();
        let result = aggregate.next_batch().unwrap().expect("one global row");
        let list = result
            .column(0)
            .as_any()
            .downcast_ref::<arrow::array::ListArray>()
            .unwrap();
        assert!(
            !list.is_null(0),
            "non-empty input must produce a non-null list"
        );
        let values = list.value(0);
        let values = values.as_primitive::<Int64Type>();
        let actual = (0..values.len())
            .map(|row| (!values.is_null(row)).then(|| values.value(row)))
            .collect::<Vec<_>>();
        assert_eq!(actual, vec![None, Some(2), Some(2), Some(3), Some(9)]);
    }

    #[test]
    fn array_agg_retained_pairs_are_charged_and_released() {
        let mut expr = AggExpr::new(AggFunc::ArrayAgg, "value");
        expr.array_agg_order_by = Some(vec![("sort_key".into(), true, false)]);
        let pool = QueryMemoryPool::new("array-agg-accounting", 64 * 1024).unwrap();
        let account = pool.operator("array-aggregate").unwrap();
        let mut reservations = ReservationSlab::default();
        let mut state = AggregateState::new(&expr);

        for row in 0..8 {
            let value = AggregateValue::Utf8(format!("value-{row}-{}", "v".repeat(48)));
            let key = AggregateValue::Utf8(format!("key-{row}-{}", "k".repeat(32)));
            let growth = array_agg_pair_bytes(std::slice::from_ref(&key), &value);
            reservations.reserve(&account, growth).unwrap();
            assert_eq!(state.update_array_agg(value, vec![key]).unwrap(), growth);
        }

        let retained = pool.snapshot();
        assert!(retained.current_bytes > 0);
        assert!(retained.peak_bytes <= retained.limit_bytes);
        drop(reservations);
        assert_eq!(pool.snapshot().current_bytes, 0);
    }

    #[test]
    fn array_agg_memory_limit_fails_cleanly_for_large_ordered_strings() {
        let rows = 32;
        let schema = Arc::new(Schema::new(vec![
            Field::new("value", DataType::Utf8, false),
            Field::new("sort_key", DataType::Utf8, false),
        ]));
        let batch = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(StringArray::from(
                    (0..rows)
                        .map(|i| format!("value-{i}-{}", "v".repeat(256)))
                        .collect::<Vec<_>>(),
                )),
                Arc::new(StringArray::from(
                    (0..rows)
                        .map(|i| format!("key-{i}-{}", "k".repeat(256)))
                        .collect::<Vec<_>>(),
                )),
            ],
        )
        .unwrap();
        let mut expr = AggExpr::new(AggFunc::ArrayAgg, "value");
        expr.array_agg_order_by = Some(vec![("sort_key".into(), true, false)]);
        let pool = QueryMemoryPool::new("array-agg-small-pool", 8 * 1024).unwrap();
        let mut aggregate = HashAggregate::new_with_memory(
            Box::new(Input::new(batch)),
            vec![],
            vec![expr],
            pool.operator("hash-aggregate").unwrap(),
        )
        .unwrap()
        .with_reserved_input();

        let error = aggregate.next_batch().unwrap_err().to_string();
        assert!(error.contains("query 'array-agg-small-pool' operator 'hash-aggregate'"));
        drop(aggregate);
        assert_eq!(pool.snapshot().current_bytes, 0);
        assert!(pool.snapshot().peak_bytes <= pool.snapshot().limit_bytes);
    }

    #[test]
    fn array_agg_per_group_state_limit_errors_instead_of_truncating() {
        let expr = AggExpr::new(AggFunc::ArrayAgg, "value");
        let mut state = AggregateState::new(&expr);
        let error = (0..MAX_ORDERED_STRING_AGG_VALUES)
            .find_map(|row| {
                state
                    .update_array_agg(AggregateValue::Int64(row as i64), vec![])
                    .err()
            })
            .expect("the retained-state limit should reject a large group");
        assert!(error.to_string().contains("16 MiB per-group limit"));
        let AggregateState::ArrayAgg {
            values,
            accounted_bytes,
            ..
        } = state
        else {
            panic!("expected ARRAY_AGG state");
        };
        assert!(values.len() < MAX_ORDERED_STRING_AGG_VALUES);
        assert!(accounted_bytes <= MAX_ARRAY_AGG_STATE_BYTES);
    }

    #[test]
    fn string_agg_rejects_unbounded_group_state() {
        let mut expr = AggExpr::new(AggFunc::StringAgg, "name");
        expr.delimiter = Some(",".into());
        let mut state = AggregateState::new(&expr);
        let oversized = "x".repeat(MAX_STRING_AGG_BYTES);
        state.update_utf8(&oversized).unwrap();
        let error = state.update_utf8("y").unwrap_err().to_string();
        assert!(error.contains("16 MiB per-group limit"), "{error}");
    }

    #[test]
    fn exact_unsigned_and_decimal_aggregates_survive_typed_partial_merges() {
        let cases: Vec<(ArrayRef, Vec<i128>)> = vec![
            (
                Arc::new(UInt64Array::from(vec![
                    Some(u64::MAX - 2),
                    Some(1),
                    Some(1),
                    None,
                ])),
                vec![
                    u64::MAX as i128,
                    1,
                    (u64::MAX - 2) as i128,
                    (u64::MAX - 1) as i128,
                ],
            ),
            (
                Arc::new(
                    arrow::array::Decimal128Array::from(vec![
                        Some(100000000000000000001i128),
                        Some(-100000000000000000000i128),
                        Some(2),
                        Some(2),
                        None,
                    ])
                    .with_precision_and_scale(30, 7)
                    .unwrap(),
                ),
                vec![5, -100000000000000000000, 100000000000000000001, 3],
            ),
        ];
        for (array, expected) in cases {
            let schema = Arc::new(Schema::new(vec![Field::new(
                "v",
                array.data_type().clone(),
                true,
            )]));
            let batch = RecordBatch::try_new(schema.clone(), vec![array]).unwrap();
            let expressions = vec![
                AggExpr::new(AggFunc::Sum, "v"),
                AggExpr::new(AggFunc::Min, "v"),
                AggExpr::new(AggFunc::Max, "v"),
                AggExpr::new(AggFunc::Sum, "v").distinct(),
            ];
            let types = aggregate_output_types(&expressions, &schema).unwrap();
            let mut local = HashAggregate::new(
                Box::new(Input::new(batch.clone())),
                vec![],
                expressions.clone(),
            )
            .unwrap();
            let actual = local.next_batch().unwrap().unwrap();
            for (index, expected) in expected.iter().enumerate() {
                let value = match actual.column(index).data_type() {
                    DataType::UInt64 => actual
                        .column(index)
                        .as_primitive::<arrow::datatypes::UInt64Type>()
                        .value(0) as i128,
                    DataType::Decimal128(_, _) => actual
                        .column(index)
                        .as_primitive::<arrow::datatypes::Decimal128Type>()
                        .value(0),
                    _ => panic!("lost exact type"),
                };
                assert_eq!(value, *expected);
            }
            let mut partials = Vec::new();
            for start in 0..batch.num_rows() {
                let groups = HashAggregate::new(
                    Box::new(Input::new(batch.slice(start, 1))),
                    vec![],
                    expressions.clone(),
                )
                .unwrap()
                .into_grouped_states()
                .unwrap();
                let encoded =
                    grouped_aggregate_states_to_schema_batch(&groups, &[], &types).unwrap();
                assert_eq!(
                    grouped_aggregate_output_types(&encoded.schema()).unwrap(),
                    types
                );
                partials.extend(grouped_aggregate_states_from_batches(&[encoded]).unwrap());
            }
            let merged = merge_grouped_aggregate_states(partials).unwrap();
            let final_values = finalize_grouped_aggregate_states(&merged).unwrap();
            for (value, expected) in final_values[0].values.iter().zip(expected) {
                let actual = match value {
                    FinalAggregateValue::Integer(Some(n))
                    | FinalAggregateValue::Decimal(Some(n), _) => *n,
                    _ => panic!("lost final exact value"),
                };
                assert_eq!(actual, expected);
            }
            for empty in [
                RecordBatch::new_empty(schema.clone()),
                RecordBatch::try_new(
                    schema.clone(),
                    vec![arrow::array::new_null_array(schema.field(0).data_type(), 3)],
                )
                .unwrap(),
            ] {
                let mut operator =
                    HashAggregate::new(Box::new(Input::new(empty)), vec![], expressions.clone())
                        .unwrap();
                let result = operator.next_batch().unwrap().unwrap();
                assert!(result.columns().iter().all(|array| array.is_null(0)));
                assert_eq!(
                    result
                        .schema()
                        .fields()
                        .iter()
                        .map(|f| f.data_type().clone())
                        .collect::<Vec<_>>(),
                    types
                );
            }
        }
        let batch = RecordBatch::try_from_iter(vec![(
            "v",
            Arc::new(UInt64Array::from(vec![u64::MAX, 1])) as ArrayRef,
        )])
        .unwrap();
        let mut operator = HashAggregate::new(
            Box::new(Input::new(batch)),
            vec![],
            vec![AggExpr::new(AggFunc::Sum, "v")],
        )
        .unwrap();
        assert!(operator.next_batch().is_err());
    }

    #[test]
    fn signed_integer_aggregates_and_distinct_are_exact_above_f64_precision() {
        let schema = Arc::new(Schema::new(vec![Field::new("v", DataType::Int64, true)]));
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![Arc::new(Int64Array::from(vec![
                Some(9007199254740993),
                Some(-9007199254740992),
                Some(2),
                Some(2),
                None,
            ]))],
        )
        .unwrap();
        let expressions = vec![
            AggExpr::new(AggFunc::Sum, "v"),
            AggExpr::new(AggFunc::Min, "v"),
            AggExpr::new(AggFunc::Max, "v"),
            AggExpr::new(AggFunc::Sum, "v").distinct(),
        ];
        let mut local = HashAggregate::new(
            Box::new(Input::new(batch.clone())),
            vec![],
            expressions.clone(),
        )
        .unwrap();
        let output = local.next_batch().unwrap().unwrap();
        let actual = output
            .columns()
            .iter()
            .map(|a| a.as_primitive::<Int64Type>().value(0))
            .collect::<Vec<_>>();
        assert_eq!(actual, vec![5, -9007199254740992, 9007199254740993, 3]);
        let partial = HashAggregate::new(Box::new(Input::new(batch)), vec![], expressions)
            .unwrap()
            .into_grouped_states()
            .unwrap();
        assert_eq!(
            decode_aggregate_states(&encode_aggregate_states(&partial[0].states).unwrap()).unwrap(),
            partial[0].states
        );
        let typed =
            grouped_aggregate_states_to_schema_batch(&partial, &[], &vec![DataType::Int64; 4])
                .unwrap();
        assert_eq!(
            grouped_aggregate_output_types(&typed.schema()).unwrap(),
            vec![DataType::Int64; 4]
        );
        let overflow =
            RecordBatch::try_new(schema, vec![Arc::new(Int64Array::from(vec![i64::MAX, 1]))])
                .unwrap();
        let mut aggregate = HashAggregate::new(
            Box::new(Input::new(overflow)),
            vec![],
            vec![AggExpr::new(AggFunc::Sum, "v")],
        )
        .unwrap();
        assert!(aggregate.next_batch().is_err());
    }

    #[test]
    fn decimal_sum_preserves_precision_scale_partial_state_and_null_identity() {
        let schema = Arc::new(Schema::new(vec![Field::new(
            "v",
            DataType::Decimal128(30, 4),
            true,
        )]));
        let values = arrow::array::Decimal128Array::from(vec![
            Some(100000000000000000001i128),
            Some(2),
            None,
        ])
        .with_precision_and_scale(30, 4)
        .unwrap();
        let batch = RecordBatch::try_new(schema.clone(), vec![Arc::new(values)]).unwrap();
        let expression = AggExpr::new(AggFunc::Sum, "v");
        let mut local = HashAggregate::new(
            Box::new(Input::new(batch.clone())),
            vec![],
            vec![expression.clone()],
        )
        .unwrap();
        assert_eq!(
            local.schema().field(0).data_type(),
            &DataType::Decimal128(38, 4)
        );
        let output = local.next_batch().unwrap().unwrap();
        assert_eq!(
            output
                .column(0)
                .as_primitive::<arrow::datatypes::Decimal128Type>()
                .value(0),
            100000000000000000003i128
        );
        let partial = HashAggregate::new(
            Box::new(Input::new(batch)),
            vec![],
            vec![expression.clone()],
        )
        .unwrap()
        .into_grouped_states()
        .unwrap();
        let encoded =
            grouped_aggregate_states_to_schema_batch(&partial, &[], &[DataType::Decimal128(38, 4)])
                .unwrap();
        assert_eq!(
            grouped_aggregate_output_types(&encoded.schema()).unwrap(),
            vec![DataType::Decimal128(38, 4)]
        );
        let decoded = grouped_aggregate_states_from_batches(&[encoded]).unwrap();
        assert_eq!(decoded, partial);
        let merged = merge_grouped_aggregate_states(decoded.into_iter().chain(partial)).unwrap();
        assert_eq!(
            finalize_grouped_aggregate_states(&merged).unwrap()[0].values,
            vec![FinalAggregateValue::Decimal(
                Some(200000000000000000006i128),
                4
            )]
        );
        let mut empty = HashAggregate::new(
            Box::new(Input::new(RecordBatch::new_empty(schema))),
            vec![],
            vec![expression],
        )
        .unwrap();
        assert!(empty.next_batch().unwrap().unwrap().column(0).is_null(0));
        let mut state = AggregateState::DecimalSum {
            sum: i128::MAX,
            count: 1,
            scale: 4,
        };
        assert!(state.update_decimal(1).is_err());
    }

    #[test]
    fn decimal_avg_preserves_input_type_rounds_half_away_and_merges_exactly() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("bucket", DataType::Utf8, false),
            Field::new("v", DataType::Decimal128(15, 2), true),
        ]));
        let values = arrow::array::Decimal128Array::from(vec![
            Some(101),
            Some(102),
            Some(-101),
            Some(-102),
            Some(101),
            Some(101),
            Some(102),
            None,
        ])
        .with_precision_and_scale(15, 2)
        .unwrap();
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(StringArray::from(vec![
                    "positive", "positive", "negative", "negative", "distinct", "distinct",
                    "distinct", "empty",
                ])),
                Arc::new(values),
            ],
        )
        .unwrap();
        let avg = AggExpr::new(AggFunc::Avg, "v");
        let avg_distinct = avg.clone().distinct();
        assert_eq!(
            aggregate_output_types(std::slice::from_ref(&avg), &schema).unwrap(),
            vec![DataType::Decimal128(15, 2)]
        );
        let expressions = vec![avg, avg_distinct];
        let mut local = HashAggregate::new(
            Box::new(Input::new(batch.clone())),
            vec!["bucket".into()],
            expressions.clone(),
        )
        .unwrap();
        assert_eq!(
            local.schema().field(1).data_type(),
            &DataType::Decimal128(15, 2)
        );
        assert_eq!(
            local.schema().field(2).data_type(),
            &DataType::Decimal128(15, 2)
        );
        let result = local.next_batch().unwrap().unwrap();
        let buckets = result.column(0).as_string::<i32>();
        let regular = result
            .column(1)
            .as_primitive::<arrow::datatypes::Decimal128Type>();
        let distinct = result
            .column(2)
            .as_primitive::<arrow::datatypes::Decimal128Type>();
        let mut actual = std::collections::HashMap::new();
        for row in 0..result.num_rows() {
            actual.insert(
                buckets.value(row),
                (
                    regular.is_valid(row).then(|| regular.value(row)),
                    distinct.is_valid(row).then(|| distinct.value(row)),
                ),
            );
        }
        assert_eq!(actual["positive"], (Some(102), Some(102)));
        assert_eq!(actual["negative"], (Some(-102), Some(-102)));
        assert_eq!(actual["distinct"], (Some(101), Some(102)));
        assert_eq!(actual["empty"], (None, None));

        let partial = HashAggregate::new(
            Box::new(Input::new(batch)),
            vec!["bucket".into()],
            expressions,
        )
        .unwrap()
        .into_grouped_states()
        .unwrap();
        let encoded = encode_grouped_aggregate_states(&partial).unwrap();
        let decoded = decode_grouped_aggregate_states(&encoded).unwrap();
        assert_eq!(decoded, partial);
        let round_tripped = merge_grouped_aggregate_states(decoded).unwrap();
        let finalized = finalize_grouped_aggregate_states(&round_tripped).unwrap();
        let by_bucket = finalized
            .iter()
            .map(|group| {
                let AggregateValue::Utf8(bucket) = &group.group_keys[0] else {
                    panic!("expected text group key");
                };
                (bucket.as_str(), group.values.clone())
            })
            .collect::<std::collections::HashMap<_, _>>();
        assert_eq!(
            by_bucket["positive"],
            vec![
                FinalAggregateValue::Decimal(Some(102), 2),
                FinalAggregateValue::Decimal(Some(102), 2),
            ]
        );
        assert_eq!(
            by_bucket["negative"],
            vec![
                FinalAggregateValue::Decimal(Some(-102), 2),
                FinalAggregateValue::Decimal(Some(-102), 2),
            ]
        );
        assert_eq!(
            by_bucket["distinct"],
            vec![
                FinalAggregateValue::Decimal(Some(101), 2),
                FinalAggregateValue::Decimal(Some(102), 2),
            ]
        );
        assert_eq!(
            by_bucket["empty"],
            vec![
                FinalAggregateValue::Decimal(None, 2),
                FinalAggregateValue::Decimal(None, 2),
            ]
        );
    }

    #[test]
    fn typed_partial_schema_survives_empty_and_null_groups() {
        for groups in [
            vec![],
            vec![GroupedAggregateState {
                group_keys: vec![AggregateValue::Null],
                states: vec![AggregateState::Count(1)],
            }],
        ] {
            let batch =
                grouped_aggregate_states_to_typed_batch(&groups, &[DataType::Int64]).unwrap();
            let mut bytes = Vec::new();
            {
                let mut writer = StreamWriter::try_new(&mut bytes, &batch.schema()).unwrap();
                writer.write(&batch).unwrap();
                writer.finish().unwrap();
            }
            let reader = StreamReader::try_new(Cursor::new(&bytes), None).unwrap();
            assert_eq!(
                grouped_aggregate_key_types(&reader.schema()).unwrap(),
                vec![DataType::Int64]
            );
            assert_eq!(decode_grouped_aggregate_states(&bytes).unwrap(), groups);
        }
        let wrong = vec![GroupedAggregateState {
            group_keys: vec![AggregateValue::Utf8("x".into())],
            states: vec![AggregateState::Count(1)],
        }];
        assert!(grouped_aggregate_states_to_typed_batch(&wrong, &[DataType::Int64]).is_err());
    }

    #[test]
    fn malformed_state_counts_fail_before_allocating_declared_capacity() {
        assert!(decode_group_keys(&u64::MAX.to_le_bytes()).is_err());
        assert!(decode_distinct_values(&u64::MAX.to_le_bytes()).is_err());
    }

    #[test]
    fn fixed_width_integer_distinct_states_are_deterministic_compact_and_round_trip() {
        let cases = [
            (
                DistinctSet::from([
                    AggregateValue::Int32(i32::MIN),
                    AggregateValue::Int32(17),
                    AggregateValue::Int32(-3),
                    AggregateValue::Int32(i32::MAX),
                ]),
                4,
            ),
            (
                DistinctSet::from([
                    AggregateValue::Int64(i64::MIN),
                    AggregateValue::Int64(17),
                    AggregateValue::Int64(-3),
                    AggregateValue::Int64(i64::MAX),
                ]),
                8,
            ),
            (
                DistinctSet::from([
                    AggregateValue::UInt64(0),
                    AggregateValue::UInt64(17),
                    AggregateValue::UInt64(u64::MAX),
                    AggregateValue::UInt64(3),
                ]),
                8,
            ),
        ];

        for (values, width) in cases {
            let encoded = encode_distinct_values(&values).unwrap();
            assert!(encoded.starts_with(DISTINCT_FIXED_MAGIC));
            assert_eq!(decode_distinct_values(&encoded).unwrap(), values);
            assert_eq!(encode_distinct_values(&values).unwrap(), encoded);

            // Recreate the legacy codec to assert both decoder compatibility
            // and the payload reduction without relying on implementation
            // constants in the expected byte count.
            let mut legacy_values = values
                .iter()
                .map(encode_aggregate_value)
                .collect::<Result<Vec<_>>>()
                .unwrap();
            legacy_values.sort_unstable();
            let mut legacy = Vec::new();
            write_u64(&mut legacy, legacy_values.len()).unwrap();
            for value in legacy_values {
                write_u64(&mut legacy, value.len()).unwrap();
                legacy.extend_from_slice(&value);
            }
            assert_eq!(decode_distinct_values(&legacy).unwrap(), values);
            assert_eq!(
                encoded.len(),
                DISTINCT_FIXED_MAGIC.len() + 1 + 8 + values.len() * width
            );
            assert!(encoded.len() < legacy.len());
        }

        for values in [
            DistinctSet::new(),
            DistinctSet::from([AggregateValue::Int64(1), AggregateValue::UInt64(1)]),
        ] {
            let encoded = encode_distinct_values(&values).unwrap();
            assert!(!encoded.starts_with(DISTINCT_FIXED_MAGIC));
            assert_eq!(decode_distinct_values(&encoded).unwrap(), values);
        }
    }

    #[test]
    fn fixed_width_distinct_decoder_rejects_truncated_or_unknown_states() {
        let mut truncated = DISTINCT_FIXED_MAGIC.to_vec();
        truncated.push(VALUE_INT64);
        write_u64(&mut truncated, 2).unwrap();
        truncated.extend_from_slice(&1_i64.to_le_bytes());
        assert!(decode_distinct_values(&truncated).is_err());

        let mut overflowing = DISTINCT_FIXED_MAGIC.to_vec();
        overflowing.push(VALUE_INT64);
        write_u64(&mut overflowing, usize::MAX).unwrap();
        assert!(decode_distinct_values(&overflowing).is_err());

        let mut trailing = DISTINCT_FIXED_MAGIC.to_vec();
        trailing.push(VALUE_INT32);
        write_u64(&mut trailing, 1).unwrap();
        trailing.extend_from_slice(&7_i32.to_le_bytes());
        trailing.push(0);
        assert!(decode_distinct_values(&trailing).is_err());

        let mut unknown = DISTINCT_FIXED_MAGIC.to_vec();
        unknown.push(VALUE_UTF8);
        write_u64(&mut unknown, 0).unwrap();
        assert!(decode_distinct_values(&unknown).is_err());
    }

    #[test]
    fn exact_typed_group_keys_round_trip_local_and_partial() {
        use arrow::datatypes::TimeUnit;
        let cases = [
            (DataType::UInt64, AggregateValue::UInt64(u64::MAX)),
            (
                DataType::Decimal128(38, 7),
                AggregateValue::Decimal128(9999999999999999999999999999999999999, 7),
            ),
            (DataType::Date32, AggregateValue::Int32(20000)),
            (DataType::Date64, AggregateValue::Int64(1728000000000)),
            (
                DataType::Timestamp(TimeUnit::Nanosecond, Some("UTC".into())),
                AggregateValue::Int64(1728000000000000001),
            ),
            (
                DataType::Timestamp(TimeUnit::Microsecond, None),
                AggregateValue::Int64(-1728000000000001),
            ),
        ];
        for (data_type, key) in cases {
            let keys = vec![key.clone(), key.clone(), AggregateValue::Null];
            let col = aggregate_key_column(&keys, &data_type).unwrap();
            let schema = Arc::new(Schema::new(vec![Field::new(
                "key",
                data_type.clone(),
                true,
            )]));
            let batch = RecordBatch::try_new(schema, vec![col]).unwrap();
            let mut local = HashAggregate::new(
                Box::new(Input::new(batch.clone())),
                vec!["key".into()],
                vec![AggExpr::new(AggFunc::Count, "*")],
            )
            .unwrap();
            let output = local.next_batch().unwrap().unwrap();
            assert_eq!(output.schema().field(0).data_type(), &data_type);
            assert_eq!(output.num_rows(), 2);
            let aggregate = HashAggregate::new(
                Box::new(Input::new(batch)),
                vec!["key".into()],
                vec![AggExpr::new(AggFunc::Count, "*")],
            )
            .unwrap();
            let partials = aggregate.into_grouped_states().unwrap();
            assert!(
                partials.iter().any(|g| g.group_keys == vec![key.clone()]
                    && g.states == vec![AggregateState::Count(2)])
            );
            let encoded = grouped_aggregate_states_to_typed_batch(
                &partials,
                std::slice::from_ref(&data_type),
            )
            .unwrap();
            assert_eq!(
                grouped_aggregate_key_types(&encoded.schema()).unwrap(),
                vec![data_type.clone()]
            );
            let decoded = grouped_aggregate_states_from_batches(&[encoded]).unwrap();
            assert!(decoded.iter().any(|g| g.group_keys == vec![key.clone()]));
            let empty =
                grouped_aggregate_states_to_typed_batch(&[], std::slice::from_ref(&data_type))
                    .unwrap();
            assert_eq!(
                grouped_aggregate_key_types(&empty.schema()).unwrap(),
                vec![data_type]
            );
        }
    }

    #[test]
    fn dictionary_utf8_group_keys_and_extrema_use_logical_values() {
        let dictionary: arrow::array::Int32DictionaryArray =
            vec!["b", "a", "b", "c"].into_iter().collect();
        let schema = Arc::new(Schema::new(vec![Field::new(
            "category",
            dictionary.data_type().clone(),
            false,
        )]));
        let batch = RecordBatch::try_new(schema, vec![Arc::new(dictionary)]).unwrap();

        let mut grouped = HashAggregate::new(
            Box::new(Input::new(batch.clone())),
            vec!["category".into()],
            vec![AggExpr::new(AggFunc::Count, "*")],
        )
        .unwrap();
        let output = grouped.next_batch().unwrap().unwrap();
        assert_eq!(output.schema().field(0).data_type(), &DataType::Utf8);
        let keys = output.column(0).as_string::<i32>();
        let counts = output
            .column(1)
            .as_primitive::<arrow::datatypes::Int64Type>();
        let mut result = HashMap::new();
        for row in 0..output.num_rows() {
            result.insert(keys.value(row).to_owned(), counts.value(row));
        }
        assert_eq!(
            result,
            HashMap::from([
                (String::from("a"), 1),
                (String::from("b"), 2),
                (String::from("c"), 1)
            ])
        );

        let mut extrema = HashAggregate::new(
            Box::new(Input::new(batch)),
            vec![],
            vec![
                AggExpr::new(AggFunc::Min, "category"),
                AggExpr::new(AggFunc::Max, "category"),
            ],
        )
        .unwrap();
        let output = extrema.next_batch().unwrap().unwrap();
        assert_eq!(output.column(0).as_string::<i32>().value(0), "a");
        assert_eq!(output.column(1).as_string::<i32>().value(0), "c");
    }

    use std::collections::VecDeque;

    struct Input {
        schema: SchemaRef,
        batches: VecDeque<RecordBatch>,
    }
    impl Input {
        fn new(batch: RecordBatch) -> Self {
            Self {
                schema: batch.schema(),
                batches: VecDeque::from([batch]),
            }
        }
    }
    impl BatchOperator for Input {
        fn schema(&self) -> &SchemaRef {
            &self.schema
        }
        fn next_batch(&mut self) -> Result<Option<RecordBatch>> {
            Ok(self.batches.pop_front())
        }
    }

    #[test]
    fn timestamp_min_max_preserves_units_timezone_and_exact_values() {
        use arrow::datatypes::TimeUnit;
        for unit in [
            TimeUnit::Second,
            TimeUnit::Millisecond,
            TimeUnit::Microsecond,
            TimeUnit::Nanosecond,
        ] {
            let data_type = DataType::Timestamp(unit, Some("UTC".into()));
            // Adjacent values above f64's exact integer range must stay distinct.
            let low = 9_007_199_254_740_992_i64;
            let high = low + 1;
            let timestamps = arrow::compute::cast(
                &Int64Array::from(vec![Some(high), None, Some(low), None]),
                &data_type,
            )
            .unwrap();
            let batch = RecordBatch::try_new(
                Arc::new(Schema::new(vec![
                    Field::new("g", DataType::Int64, false),
                    Field::new("t", data_type.clone(), true),
                ])),
                vec![Arc::new(Int64Array::from(vec![1, 1, 1, 2])), timestamps],
            )
            .unwrap();
            for grouped in [false, true] {
                let mut aggregate = HashAggregate::new(
                    Box::new(Input::new(batch.clone())),
                    if grouped { vec!["g".into()] } else { vec![] },
                    vec![
                        AggExpr::new(AggFunc::Min, "t"),
                        AggExpr::new(AggFunc::Max, "t"),
                    ],
                )
                .unwrap();
                let result = aggregate.next_batch().unwrap().unwrap();
                let offset = usize::from(grouped);
                assert_eq!(result.column(offset).data_type(), &data_type);
                assert_eq!(result.column(offset + 1).data_type(), &data_type);
                let min = arrow::compute::cast(result.column(offset), &DataType::Int64).unwrap();
                let max =
                    arrow::compute::cast(result.column(offset + 1), &DataType::Int64).unwrap();
                for row in 0..result.num_rows() {
                    if grouped && result.column(0).as_primitive::<Int64Type>().value(row) == 2 {
                        assert!(min.is_null(row));
                        assert!(max.is_null(row));
                    } else {
                        assert_eq!(min.as_primitive::<Int64Type>().value(row), low);
                        assert_eq!(max.as_primitive::<Int64Type>().value(row), high);
                    }
                }
            }
        }
    }

    #[test]
    fn count_distinct_ignores_nulls_and_deduplicates_values() {
        let schema = Arc::new(Schema::new(vec![Field::new("value", DataType::Utf8, true)]));
        let batch = RecordBatch::try_new(
            schema,
            vec![Arc::new(StringArray::from(vec![
                Some("a"),
                Some("a"),
                None,
                Some("b"),
            ]))],
        )
        .unwrap();
        let mut aggregate = HashAggregate::new(
            Box::new(Input::new(batch)),
            Vec::new(),
            vec![AggExpr::new(AggFunc::Count, "value").distinct()],
        )
        .unwrap();
        let result = aggregate.next_batch().unwrap().unwrap();
        assert_eq!(
            result
                .column(0)
                .as_primitive::<arrow::datatypes::Int64Type>()
                .value(0),
            2
        );
    }

    #[test]
    fn real_numeric_aggregates_preserve_real_output_type() {
        let schema = Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Float32,
            true,
        )]));
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![Arc::new(arrow::array::Float32Array::from(vec![
                Some(1.25),
                None,
                Some(2.5),
            ]))],
        )
        .unwrap();
        let expressions = vec![
            AggExpr::new(AggFunc::Sum, "value"),
            AggExpr::new(AggFunc::Avg, "value"),
            AggExpr::new(AggFunc::Min, "value"),
            AggExpr::new(AggFunc::Max, "value"),
        ];

        assert_eq!(
            aggregate_output_types(&expressions, &schema).unwrap(),
            vec![DataType::Float32; 4]
        );

        let mut aggregate =
            HashAggregate::new(Box::new(Input::new(batch)), vec![], expressions).unwrap();
        let result = aggregate.next_batch().unwrap().unwrap();
        for column in result.columns() {
            assert_eq!(column.data_type(), &DataType::Float32);
        }
        let values = result
            .columns()
            .iter()
            .map(|column| {
                column
                    .as_primitive::<arrow::datatypes::Float32Type>()
                    .value(0)
            })
            .collect::<Vec<_>>();
        assert_eq!(values, vec![3.75, 1.875, 1.25, 2.5]);
    }

    #[test]
    fn count_distinct_nested_values_ignores_arrow_offsets() {
        use arrow::array::{Int32Builder, ListBuilder};

        let mut values = ListBuilder::new(Int32Builder::new());
        values.values().append_value(1);
        values.values().append_value(2);
        values.append(true);
        // This is a separate list slot with the same logical value.  Its
        // physical offset differs and must not create a second distinct key.
        values.values().append_value(1);
        values.values().append_value(2);
        values.append(true);
        values.values().append_value(2);
        values.append(true);
        values.append(false);

        let batch =
            RecordBatch::try_from_iter(vec![("value", Arc::new(values.finish()) as ArrayRef)])
                .unwrap();
        let mut aggregate = HashAggregate::new(
            Box::new(Input::new(batch)),
            Vec::new(),
            vec![AggExpr::new(AggFunc::Count, "value").distinct()],
        )
        .unwrap();
        let result = aggregate.next_batch().unwrap().unwrap();
        assert_eq!(
            result
                .column(0)
                .as_primitive::<arrow::datatypes::Int64Type>()
                .value(0),
            2
        );
    }

    #[test]
    fn distinct_admission_handles_hash_neighbors_and_duplicates_at_a_full_budget() {
        let pool =
            QueryMemoryPool::new("distinct-probe", AGGREGATE_RESERVATION_SLAB_BYTES).unwrap();
        let account = pool.operator("distinct").unwrap();
        let mut reservations = ReservationSlab::default();
        let mut state = AggregateState::CountDistinct(DistinctSet::new());
        assert!(
            admit_distinct_value(
                &mut state,
                AggregateValue::Int64(1),
                Some(&account),
                &mut reservations,
            )
            .unwrap()
        );
        // Consume the rest of the slab to exercise the membership check used at
        // reservation boundaries. A duplicate must not request more memory.
        reservations.available = 0;
        let calls = pool.snapshot().reservation_calls;
        assert!(
            !admit_distinct_value(
                &mut state,
                AggregateValue::Int64(1),
                Some(&account),
                &mut reservations,
            )
            .unwrap()
        );
        assert_eq!(pool.snapshot().reservation_calls, calls);
        // Similar hash inputs with different typed identities remain distinct.
        assert!(
            admit_distinct_value(
                &mut state,
                AggregateValue::UInt64(1),
                None,
                &mut reservations,
            )
            .unwrap()
        );
        assert_eq!(state.count_result().unwrap(), 2);
        drop(reservations);
        assert_eq!(pool.snapshot().current_bytes, 0);
    }

    #[test]
    fn aggregate_metrics_count_rows_groups_and_admitted_distinct_values() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("group_key", DataType::Utf8, false),
            Field::new("value", DataType::Utf8, true),
        ]));
        let batch = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(StringArray::from(vec!["a", "a", "b", "b"])),
                Arc::new(StringArray::from(vec![
                    Some("x"),
                    Some("x"),
                    Some("y"),
                    None,
                ])),
            ],
        )
        .unwrap();
        let pool = QueryMemoryPool::new("aggregate-metrics", 1024 * 1024).unwrap();
        let mut aggregate = HashAggregate::new_with_memory(
            Box::new(Input::new(batch)),
            vec!["group_key".into()],
            vec![AggExpr::new(AggFunc::Count, "value").distinct()],
            pool.operator("aggregate").unwrap(),
        )
        .unwrap();
        assert!(aggregate.next_batch().unwrap().is_some());
        let snapshot = aggregate_metrics(&pool).unwrap().snapshot();
        assert_eq!(snapshot.input_rows, 4);
        assert_eq!(snapshot.groups_created, 2);
        assert_eq!(snapshot.distinct_values_admitted, 2);
        assert!(pool.snapshot().reservation_calls <= 3);
        assert!(pool.snapshot().reservation_bytes > 0);
    }

    #[test]
    fn memory_aware_aggregate_bounds_group_and_distinct_state() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("group_key", DataType::Utf8, false),
            Field::new("value", DataType::Utf8, false),
        ]));
        let batch = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(StringArray::from(vec!["a", "b", "c"])),
                Arc::new(StringArray::from(vec!["one", "two", "three"])),
            ],
        )
        .unwrap();
        let pool = kaveon_core::QueryMemoryPool::new("bounded-aggregate", 256).unwrap();
        let account = pool.operator("hash-aggregate").unwrap();
        let mut aggregate = HashAggregate::new_with_memory(
            Box::new(Input::new(batch)),
            vec!["group_key".into()],
            vec![AggExpr::new(AggFunc::Count, "value").distinct()],
            account,
        )
        .unwrap();

        let error = aggregate.next_batch().unwrap_err().to_string();
        assert!(error.contains("query 'bounded-aggregate' operator 'hash-aggregate'"));
        drop(aggregate);
        assert_eq!(pool.snapshot().current_bytes, 0);
        assert!(pool.snapshot().peak_bytes <= pool.snapshot().limit_bytes);
    }

    #[test]
    fn high_cardinality_integer_groups_are_exact_and_memory_bounded() {
        let rows = 250_000_i64;
        let groups = 4_096_i64;
        let batch = RecordBatch::try_from_iter(vec![
            (
                "group_key",
                Arc::new(Int64Array::from_iter_values(
                    (0..rows).map(|row| row % groups),
                )) as ArrayRef,
            ),
            (
                "value",
                Arc::new(Int64Array::from_iter_values(0..rows)) as ArrayRef,
            ),
        ])
        .unwrap();
        let pool = kaveon_core::QueryMemoryPool::new("high-cardinality", 32 * 1024 * 1024).unwrap();
        let mut aggregate = HashAggregate::new_with_memory(
            Box::new(Input::new(batch)),
            vec!["group_key".into()],
            vec![
                AggExpr::new(AggFunc::Count, "*"),
                AggExpr::new(AggFunc::Sum, "value"),
            ],
            pool.operator("hash-aggregate").unwrap(),
        )
        .unwrap();
        let output = aggregate.next_batch().unwrap().unwrap();
        assert_eq!(output.num_rows(), groups as usize);
        let keys = output.column(0).as_primitive::<Int64Type>();
        let counts = output
            .column(1)
            .as_primitive::<arrow::datatypes::Int64Type>();
        let sums = output.column(2).as_primitive::<Int64Type>();
        let actual = (0..output.num_rows())
            .map(|row| (keys.value(row), (counts.value(row), sums.value(row))))
            .collect::<std::collections::BTreeMap<_, _>>();
        for key in 0..groups {
            let expected_values = (key..rows).step_by(groups as usize).collect::<Vec<_>>();
            assert_eq!(
                actual[&key],
                (
                    expected_values.len() as i64,
                    expected_values.iter().sum::<i64>()
                )
            );
        }
        drop(output);
        drop(aggregate);
        let snapshot = pool.snapshot();
        assert_eq!(snapshot.current_bytes, 0);
        assert!(snapshot.peak_bytes <= snapshot.limit_bytes);
        assert!(snapshot.reservation_calls < 100);
    }

    #[test]
    fn dense_integer_groups_preserve_null_negative_sparse_and_nullable_sum() {
        let batch = RecordBatch::try_from_iter(vec![
            (
                "group_key",
                Arc::new(Int64Array::from(vec![
                    Some(2),
                    Some(2),
                    None,
                    Some(-9),
                    Some(2_000_000),
                    Some(2_000_000),
                ])) as ArrayRef,
            ),
            (
                "value",
                Arc::new(Int64Array::from(vec![
                    Some(i64::MAX),
                    Some(-i64::MAX),
                    None,
                    Some(-7),
                    Some(5),
                    None,
                ])) as ArrayRef,
            ),
        ])
        .unwrap();
        let pool = QueryMemoryPool::new("dense-groups", 1024 * 1024).unwrap();
        let mut aggregate = HashAggregate::new_with_memory(
            Box::new(Input::new(batch)),
            vec!["group_key".into()],
            vec![
                AggExpr::new(AggFunc::Count, "*"),
                AggExpr::new(AggFunc::Sum, "value"),
            ],
            pool.operator("aggregate").unwrap(),
        )
        .unwrap();
        let output = aggregate.next_batch().unwrap().unwrap();
        let keys = output.column(0).as_primitive::<Int64Type>();
        let counts = output
            .column(1)
            .as_primitive::<arrow::datatypes::Int64Type>();
        let sums = output.column(2).as_primitive::<Int64Type>();
        let actual = (0..output.num_rows())
            .map(|row| {
                (
                    (!keys.is_null(row)).then(|| keys.value(row)),
                    (
                        counts.value(row),
                        (!sums.is_null(row)).then(|| sums.value(row)),
                    ),
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(actual[&Some(2)], (2, Some(0)));
        assert_eq!(actual[&None], (1, None));
        assert_eq!(actual[&Some(-9)], (1, Some(-7)));
        assert_eq!(actual[&Some(2_000_000)], (2, Some(5)));
        drop(output);
        drop(aggregate);
        assert_eq!(pool.snapshot().current_bytes, 0);
    }

    #[test]
    fn grouped_count_and_int64_sum_batch_path_preserves_nulls_and_exactness() {
        let batch = RecordBatch::try_from_iter(vec![
            (
                "group_key",
                Arc::new(StringArray::from(vec!["a", "a", "b", "b"])) as ArrayRef,
            ),
            (
                "value",
                Arc::new(Int64Array::from(vec![
                    Some(9_007_199_254_740_993),
                    Some(1),
                    None,
                    Some(-7),
                ])) as ArrayRef,
            ),
        ])
        .unwrap();
        let pool = QueryMemoryPool::new("count-sum-batch", 1024 * 1024).unwrap();
        let mut aggregate = HashAggregate::new_with_memory(
            Box::new(Input::new(batch)),
            vec!["group_key".into()],
            vec![
                AggExpr::new(AggFunc::Count, "*"),
                AggExpr::new(AggFunc::Sum, "value"),
            ],
            pool.operator("aggregate").unwrap(),
        )
        .unwrap();
        let output = aggregate.next_batch().unwrap().unwrap();
        let keys = output.column(0).as_string::<i32>();
        let counts = output
            .column(1)
            .as_primitive::<arrow::datatypes::Int64Type>();
        let sums = output.column(2).as_primitive::<Int64Type>();
        let actual = (0..output.num_rows())
            .map(|row| {
                (
                    keys.value(row).to_owned(),
                    (counts.value(row), sums.value(row)),
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(actual["a"], (2, 9_007_199_254_740_994));
        assert_eq!(actual["b"], (2, -7));
        drop(output);
        drop(aggregate);
        assert_eq!(pool.snapshot().current_bytes, 0);
    }

    #[test]
    fn columnar_partial_batch_decodes_to_the_row_paths_groups() {
        // The same rows through the columnar partial (keys and states
        // encoded from the columns) and through the row encoder: identical
        // groups once decoded, and the columnar batch carries the key and
        // output type metadata the final stage reads.
        let make = |keys: Vec<Option<i64>>, names: Vec<Option<&str>>, ints: Vec<Option<i64>>| {
            RecordBatch::try_from_iter(vec![
                ("k", Arc::new(Int64Array::from(keys)) as ArrayRef),
                ("n", Arc::new(StringArray::from(names)) as ArrayRef),
                ("i", Arc::new(Int64Array::from(ints)) as ArrayRef),
            ])
            .unwrap()
        };
        let batches = [
            make(
                vec![Some(1), None, Some(1), Some(2)],
                vec![Some("a"), Some("b"), Some("a"), None],
                vec![Some(4), None, Some(9), Some(1)],
            ),
            make(
                vec![None, Some(2), Some(1)],
                vec![Some("b"), None, Some("a")],
                vec![Some(2), Some(3), Some(5)],
            ),
        ];
        let aggregates = || {
            vec![
                AggExpr::new(AggFunc::Count, "*"),
                AggExpr::new(AggFunc::Sum, "i"),
                AggExpr::new(AggFunc::Min, "n"),
                AggExpr::new(AggFunc::Avg, "i"),
            ]
        };
        let input = || {
            let mut input = Input::new(batches[0].clone());
            input.batches.push_back(batches[1].clone());
            Box::new(input)
        };
        let group_types = [DataType::Int64, DataType::Utf8];
        let output_types = aggregate_output_types(&aggregates(), &batches[0].schema()).unwrap();
        let pool = QueryMemoryPool::new("columnar-partial", 1024 * 1024).unwrap();
        let columnar = HashAggregate::new_with_memory(
            input(),
            vec!["k".into(), "n".into()],
            aggregates(),
            pool.operator("aggregate").unwrap(),
        )
        .unwrap();
        assert!(columnar.columnar_key_types().is_some());
        let (columnar_batch, reservations) = columnar
            .into_partial_batch(&group_types, &output_types)
            .unwrap();
        assert!(!reservations.is_empty());
        assert_eq!(
            grouped_aggregate_key_types(&columnar_batch.schema()).unwrap(),
            group_types
        );
        assert_eq!(
            grouped_aggregate_output_types(&columnar_batch.schema()).unwrap(),
            output_types
        );

        let rows = HashAggregate::new(input(), vec!["k".into(), "n".into()], aggregates()).unwrap();
        let (states, _) = rows.into_grouped_states_with_reservations().unwrap();
        let row_batch =
            grouped_aggregate_states_to_schema_batch(&states, &group_types, &output_types).unwrap();

        let decoded = |batch: &RecordBatch| {
            let mut groups = grouped_aggregate_states_from_batches(std::slice::from_ref(batch))
                .unwrap()
                .into_iter()
                .map(|group| {
                    (
                        format!("{:?}", group.group_keys),
                        format!("{:?}", group.states),
                    )
                })
                .collect::<Vec<_>>();
            groups.sort();
            groups
        };
        assert_eq!(decoded(&columnar_batch), decoded(&row_batch));
        assert_eq!(columnar_batch.num_rows(), 3);
    }

    #[test]
    fn typed_count_distinct_exchange_validates_output_type_and_unions_partials() {
        let first = vec![GroupedAggregateState {
            group_keys: vec![AggregateValue::Int64(7)],
            states: vec![AggregateState::CountDistinct(DistinctSet::from([
                AggregateValue::Int64(11),
                AggregateValue::Int64(13),
            ]))],
        }];
        let second = vec![GroupedAggregateState {
            group_keys: vec![AggregateValue::Int64(7)],
            states: vec![AggregateState::CountDistinct(DistinctSet::from([
                AggregateValue::Int64(13),
                AggregateValue::Int64(17),
            ]))],
        }];
        let first_batch = grouped_aggregate_states_to_schema_batch(
            &first,
            &[DataType::Int64],
            &[DataType::UInt64],
        )
        .unwrap();
        let second_batch = grouped_aggregate_states_to_schema_batch(
            &second,
            &[DataType::Int64],
            &[DataType::UInt64],
        )
        .unwrap();

        let partials = grouped_aggregate_states_from_batches(&[first_batch, second_batch]).unwrap();
        let merged = merge_grouped_aggregate_states(partials).unwrap();
        assert_eq!(merged[0].states[0].count_result().unwrap(), 3);
        assert_eq!(
            finalize_grouped_aggregate_states(&merged).unwrap()[0].values,
            vec![FinalAggregateValue::Count(3)]
        );

        let wrong_output = attach_output_types(
            grouped_aggregate_states_to_typed_batch(&first, &[DataType::Int64]).unwrap(),
            &[DataType::Float64],
        )
        .unwrap();
        let error = grouped_aggregate_states_from_batches(&[wrong_output]).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("aggregate state/output type mismatch")
        );

        let stream_batch = grouped_aggregate_states_to_schema_batch(
            &first,
            &[DataType::Int64],
            &[DataType::UInt64],
        )
        .unwrap();
        let stream_batch = attach_output_types(stream_batch, &[DataType::Float64]).unwrap();
        let mut bytes = Vec::new();
        {
            let mut writer = StreamWriter::try_new(&mut bytes, &stream_batch.schema()).unwrap();
            writer.write(&stream_batch).unwrap();
            writer.finish().unwrap();
        }
        let stream_error = decode_grouped_aggregate_states(&bytes).unwrap_err();
        assert!(
            stream_error
                .to_string()
                .contains("aggregate state/output type mismatch")
        );
    }

    #[test]
    fn integer_key_path_matches_the_general_path_for_every_state_kind() {
        // One Int64 key with nulls, integer and float measures with nulls,
        // two batches — the same shape through the integer-key path and,
        // with the key cast to a string, through the general path.
        let make = |keys: Vec<Option<i64>>, ints: Vec<Option<i64>>, floats: Vec<Option<f64>>| {
            RecordBatch::try_from_iter(vec![
                ("k", Arc::new(Int64Array::from(keys)) as ArrayRef),
                ("i", Arc::new(Int64Array::from(ints)) as ArrayRef),
                ("f", Arc::new(Float64Array::from(floats)) as ArrayRef),
            ])
            .unwrap()
        };
        let batches = [
            make(
                vec![Some(7), Some(-2), None, Some(7), Some(900_000_000_000)],
                vec![Some(4), Some(-2), Some(9), None, Some(1)],
                vec![Some(1.5), None, Some(2.0), Some(0.5), Some(3.0)],
            ),
            make(
                vec![Some(-2), Some(7), None, Some(-2)],
                vec![Some(10), Some(6), Some(1), None],
                vec![Some(-3.0), Some(2.5), None, Some(4.0)],
            ),
        ];
        let aggregates = || {
            vec![
                AggExpr::new(AggFunc::Count, "*"),
                AggExpr::new(AggFunc::Count, "i"),
                AggExpr::new(AggFunc::Sum, "i"),
                AggExpr::new(AggFunc::Min, "i"),
                AggExpr::new(AggFunc::Max, "i"),
                AggExpr::new(AggFunc::Avg, "i"),
                AggExpr::new(AggFunc::Sum, "f"),
                AggExpr::new(AggFunc::Min, "f"),
                AggExpr::new(AggFunc::Max, "f"),
                AggExpr::new(AggFunc::Avg, "f"),
            ]
        };
        let mut input = Input::new(batches[0].clone());
        input.batches.push_back(batches[1].clone());
        let pool = QueryMemoryPool::new("integer-key", 1024 * 1024).unwrap();
        let mut fast = HashAggregate::new_with_memory(
            Box::new(input),
            vec!["k".into()],
            aggregates(),
            pool.operator("aggregate").unwrap(),
        )
        .unwrap();
        assert!(fast.columnar_key_types().is_some());
        let fast_output = fast.next_batch().unwrap().unwrap();

        // The general path: the same rows with the key as text.
        let stringify = |batch: &RecordBatch| {
            let keys = batch.column(0).as_primitive::<Int64Type>();
            let text: StringArray = keys.iter().map(|k| k.map(|k| k.to_string())).collect();
            RecordBatch::try_from_iter(vec![
                ("k", Arc::new(text) as ArrayRef),
                ("i", batch.column(1).clone()),
                ("f", batch.column(2).clone()),
            ])
            .unwrap()
        };
        let mut input = Input::new(stringify(&batches[0]));
        input.batches.push_back(stringify(&batches[1]));
        let mut general =
            HashAggregate::new(Box::new(input), vec!["k".into()], aggregates()).unwrap();
        let general_output = general.next_batch().unwrap().unwrap();

        let rows = |batch: &RecordBatch, key_as_text: bool| {
            let mut rows = Vec::new();
            for row in 0..batch.num_rows() {
                let key = if key_as_text {
                    let keys = batch.column(0).as_string::<i32>();
                    (!keys.is_null(row)).then(|| keys.value(row).to_owned())
                } else {
                    let keys = batch.column(0).as_primitive::<Int64Type>();
                    (!keys.is_null(row)).then(|| keys.value(row).to_string())
                };
                let values = (1..batch.num_columns())
                    .map(|column| {
                        let array = batch.column(column);
                        if array.is_null(row) {
                            "null".to_owned()
                        } else {
                            arrow::util::display::array_value_to_string(array, row).unwrap()
                        }
                    })
                    .collect::<Vec<_>>();
                rows.push((key, values));
            }
            rows.sort();
            rows
        };
        assert_eq!(rows(&fast_output, false), rows(&general_output, true));
        assert_eq!(fast_output.num_rows(), 4);
        drop(fast_output);
        drop(fast);
        assert_eq!(pool.snapshot().current_bytes, 0);
    }

    #[test]
    fn compact_multi_key_path_matches_the_general_path() {
        use arrow::array::{BooleanArray, DictionaryArray, Int32Array};
        // Three keys — an Int64, plain text and a dictionary column — with
        // nulls in each, over two batches whose dictionaries differ; the
        // compact path and the general path (keys cast to text so it is
        // taken) must agree on every group and value.
        let dictionary = |keys: Vec<Option<i32>>, values: Vec<&str>| {
            Arc::new(DictionaryArray::<Int32Type>::new(
                Int32Array::from(keys),
                Arc::new(StringArray::from(values)),
            )) as ArrayRef
        };
        let batch = |ids: Vec<Option<i64>>,
                     names: Vec<Option<&str>>,
                     dictionary_column: ArrayRef,
                     flags: Vec<Option<bool>>,
                     values: Vec<Option<i64>>| {
            RecordBatch::try_from_iter(vec![
                ("id", Arc::new(Int64Array::from(ids)) as ArrayRef),
                ("name", Arc::new(StringArray::from(names)) as ArrayRef),
                ("region", dictionary_column),
                ("flag", Arc::new(BooleanArray::from(flags)) as ArrayRef),
                ("v", Arc::new(Int64Array::from(values)) as ArrayRef),
            ])
            .unwrap()
        };
        let first = batch(
            vec![Some(1), Some(1), None, Some(2), Some(1)],
            vec![Some("a"), Some("a"), Some("b"), None, Some("a")],
            dictionary(
                vec![Some(0), Some(1), Some(0), None, Some(0)],
                vec!["x", "y"],
            ),
            vec![Some(true), Some(true), None, Some(false), Some(true)],
            vec![Some(10), Some(5), Some(1), None, Some(2)],
        );
        let second = batch(
            vec![Some(1), Some(2), None],
            vec![Some("a"), None, Some("b")],
            dictionary(vec![Some(1), None, Some(1)], vec!["y", "x"]),
            vec![Some(true), Some(false), None],
            vec![Some(7), Some(3), Some(4)],
        );
        let group_by: Vec<String> =
            vec!["id".into(), "name".into(), "region".into(), "flag".into()];
        let aggregates = || {
            vec![
                AggExpr::new(AggFunc::Count, "*"),
                AggExpr::new(AggFunc::Sum, "v"),
                AggExpr::new(AggFunc::Max, "v"),
            ]
        };
        let mut input = Input::new(first.clone());
        input.batches.push_back(second.clone());
        let pool = QueryMemoryPool::new("compact-keys", 1024 * 1024).unwrap();
        let mut compact = HashAggregate::new_with_memory(
            Box::new(input),
            group_by.clone(),
            aggregates(),
            pool.operator("aggregate").unwrap(),
        )
        .unwrap();
        assert!(compact.columnar_key_types().is_some());
        let compact_output = compact.next_batch().unwrap().unwrap();

        // The general path: an extra Float64 key column keeps it off every
        // specialised path without changing the groups.
        let widen = |batch: &RecordBatch| {
            let mut columns = batch.columns().to_vec();
            columns.push(Arc::new(Float64Array::from(vec![0.0; batch.num_rows()])) as ArrayRef);
            let mut fields = batch.schema().fields().to_vec();
            fields.push(Arc::new(Field::new("zero", DataType::Float64, true)));
            RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).unwrap()
        };
        let mut input = Input::new(widen(&first));
        input.batches.push_back(widen(&second));
        let mut general_keys = group_by.clone();
        general_keys.push("zero".into());
        let mut general = HashAggregate::new(Box::new(input), general_keys, aggregates()).unwrap();
        let general_output = general.next_batch().unwrap().unwrap();

        let rows = |batch: &RecordBatch, keys: usize| {
            let mut rows = Vec::new();
            for row in 0..batch.num_rows() {
                let mut cells = Vec::new();
                for column in (0..keys)
                    .chain(keys + usize::from(batch.num_columns() > 7)..batch.num_columns())
                {
                    let array = batch.column(column);
                    cells.push(if array.is_null(row) {
                        "null".to_owned()
                    } else {
                        arrow::util::display::array_value_to_string(array, row).unwrap()
                    });
                }
                rows.push(cells);
            }
            rows.sort();
            rows
        };
        assert_eq!(rows(&compact_output, 4), rows(&general_output, 4));
        assert_eq!(compact_output.num_rows(), 4);
        drop(compact_output);
        drop(compact);
        assert_eq!(pool.snapshot().current_bytes, 0);
    }

    #[test]
    fn count_distinct_over_dictionary_columns_admits_used_values_per_batch() {
        use arrow::array::{DictionaryArray, Int32Array};
        let dictionary = |keys: Vec<Option<i32>>, values: Vec<Option<&str>>| {
            Arc::new(DictionaryArray::<Int32Type>::new(
                Int32Array::from(keys),
                Arc::new(StringArray::from(values)),
            )) as ArrayRef
        };
        // Two batches with different dictionaries, a null key on both sides,
        // a null dictionary value, and an entry no row references ("ghost").
        let first = RecordBatch::try_from_iter(vec![
            (
                "region",
                dictionary(
                    vec![Some(0), Some(0), Some(1), None, Some(1)],
                    vec![Some("asia"), Some("europe"), Some("ghost")],
                ),
            ),
            (
                "country",
                dictionary(
                    vec![Some(0), Some(1), Some(2), Some(0), Some(3)],
                    vec![Some("in"), Some("jp"), Some("de"), None, Some("ghost")],
                ),
            ),
        ])
        .unwrap();
        let second = RecordBatch::try_from_iter(vec![
            (
                "region",
                dictionary(
                    vec![Some(1), Some(0), None],
                    vec![Some("europe"), Some("asia")],
                ),
            ),
            (
                "country",
                dictionary(
                    vec![Some(1), Some(0), Some(0)],
                    vec![Some("fr"), Some("jp")],
                ),
            ),
        ])
        .unwrap();
        let expected = [
            (Some("asia".to_owned()), 2_i64), // in, jp
            (Some("europe".to_owned()), 2),   // de, fr
            (None, 2),                        // in, jp
        ];
        for grouped in [true, false] {
            let mut input = Input::new(first.clone());
            input.batches.push_back(second.clone());
            let pool = QueryMemoryPool::new("distinct-dictionary", 1024 * 1024).unwrap();
            let mut aggregate = HashAggregate::new_with_memory(
                Box::new(input),
                if grouped {
                    vec!["region".into()]
                } else {
                    vec![]
                },
                vec![AggExpr::new(AggFunc::Count, "country").distinct()],
                pool.operator("aggregate").unwrap(),
            )
            .unwrap();
            let output = aggregate.next_batch().unwrap().unwrap();
            if grouped {
                let keys = output.column(0).as_string::<i32>();
                let counts = output
                    .column(1)
                    .as_primitive::<arrow::datatypes::Int64Type>();
                let mut actual = (0..output.num_rows())
                    .map(|row| {
                        (
                            (!keys.is_null(row)).then(|| keys.value(row).to_owned()),
                            counts.value(row),
                        )
                    })
                    .collect::<Vec<_>>();
                actual.sort();
                let mut expected = expected.to_vec();
                expected.sort();
                assert_eq!(actual, expected);
            } else {
                let counts = output
                    .column(0)
                    .as_primitive::<arrow::datatypes::Int64Type>();
                assert_eq!(counts.value(0), 4); // in, jp, de, fr
            }
            drop(output);
            drop(aggregate);
            assert_eq!(pool.snapshot().current_bytes, 0);
        }
    }

    #[test]
    fn coded_dictionary_views_merge_null_indices_and_null_values() {
        use arrow::array::Decimal128Array;
        let keys: ArrayRef = Arc::new(Int32DictionaryArray::new(
            Int32Array::from(vec![Some(1), None, Some(0), Some(1), Some(2)]),
            Arc::new(StringViewArray::from(vec![
                None,
                Some("one"),
                Some("two"),
                Some("unused"),
            ])),
        ));
        assert_eq!(exchanged_group_key_type(keys.data_type()), DataType::Utf8);
        let prepared = prepare_keys(&keys);
        assert_eq!(prepared.key(0), GroupKey::Utf8(Arc::from("one")));
        assert_eq!(prepared.key(1), GroupKey::Null);
        assert_eq!(prepared.key(2), GroupKey::Null);
        let amounts: ArrayRef = Arc::new(
            Decimal128Array::from(vec![1, 2, 3, 4, 5])
                .with_precision_and_scale(19, 0)
                .unwrap(),
        );
        let batch = RecordBatch::try_from_iter(vec![("key", keys), ("value", amounts)]).unwrap();
        let mut op = HashAggregate::new(
            Box::new(Input::new(batch)),
            vec!["key".into()],
            vec![
                AggExpr::new(AggFunc::Count, "*"),
                AggExpr::new(AggFunc::Sum, "value"),
            ],
        )
        .unwrap();
        let out = op.next_batch().unwrap().unwrap();
        assert_eq!(out.num_rows(), 3);
        let sums = out
            .column(2)
            .as_primitive::<arrow::datatypes::Decimal128Type>();
        let counts = out.column(1).as_primitive::<Int64Type>();
        for row in 0..3 {
            assert_eq!(sums.value(row), 5);
            let key = extract_key(out.column(0), row);
            assert_eq!(
                counts.value(row),
                if key == GroupKey::Utf8(Arc::from("two")) {
                    1
                } else {
                    2
                }
            );
        }
    }

    #[test]
    fn coded_decimal_groups_preserve_scale_nulls_and_wide_intermediate_sums() {
        use arrow::array::Decimal128Array;
        let batch = |keys: Vec<Option<&str>>, values: Vec<Option<i128>>| {
            RecordBatch::try_from_iter(vec![
                ("k", Arc::new(StringArray::from(keys)) as ArrayRef),
                (
                    "v",
                    Arc::new(
                        Decimal128Array::from(values)
                            .with_precision_and_scale(19, 2)
                            .unwrap(),
                    ) as ArrayRef,
                ),
            ])
            .unwrap()
        };
        let large = i64::MAX as i128;
        let mut input = Input::new(batch(
            vec![Some("a"), None, Some("b")],
            vec![Some(large), Some(-45), None],
        ));
        input.batches.push_back(batch(
            vec![Some("b"), Some("a"), None],
            vec![None, Some(large), Some(37)],
        ));
        let pool = QueryMemoryPool::new("coded-decimals", 1024 * 1024).unwrap();
        let mut op = HashAggregate::new_with_memory(
            Box::new(input),
            vec!["k".into()],
            vec![
                AggExpr::new(AggFunc::Count, "*"),
                AggExpr::new(AggFunc::Sum, "v"),
            ],
            pool.operator("agg").unwrap(),
        )
        .unwrap();
        let out = op.next_batch().unwrap().unwrap();
        assert_eq!(out.num_rows(), 3);
        assert_eq!(out.column(2).data_type(), &DataType::Decimal128(38, 2));
        let keys = out.column(0).as_string::<i32>();
        let sums = out
            .column(2)
            .as_primitive::<arrow::datatypes::Decimal128Type>();
        for row in 0..3 {
            assert_eq!(out.column(1).as_primitive::<Int64Type>().value(row), 2);
            if keys.is_null(row) {
                assert_eq!(sums.value(row), -8);
            } else if keys.value(row) == "a" {
                assert_eq!(sums.value(row), large * 2);
            } else {
                assert_eq!(keys.value(row), "b");
                assert!(sums.is_null(row));
            }
        }
    }

    #[test]
    fn coded_string_groups_merge_across_batches_with_nulls_and_dictionaries() {
        // Two batches whose codes differ (the first batch never sees "c"),
        // a null key, a null value, and a dictionary-encoded third batch:
        // the global merge must be by value, never by per-batch code.
        let first = RecordBatch::try_from_iter(vec![
            (
                "group_key",
                Arc::new(StringArray::from(vec![
                    Some("a"),
                    Some("b"),
                    None,
                    Some("a"),
                ])) as ArrayRef,
            ),
            (
                "value",
                Arc::new(Int64Array::from(vec![Some(1), Some(10), Some(100), None])) as ArrayRef,
            ),
        ])
        .unwrap();
        let second = RecordBatch::try_from_iter(vec![
            (
                "group_key",
                Arc::new(StringArray::from(vec![Some("c"), Some("a"), Some("c")])) as ArrayRef,
            ),
            (
                "value",
                Arc::new(Int64Array::from(vec![Some(1000), Some(2), Some(3000)])) as ArrayRef,
            ),
        ])
        .unwrap();
        let mut input = Input::new(first);
        input.batches.push_back(second);
        let pool = QueryMemoryPool::new("coded-groups", 1024 * 1024).unwrap();
        let mut aggregate = HashAggregate::new_with_memory(
            Box::new(input),
            vec!["group_key".into()],
            vec![
                AggExpr::new(AggFunc::Count, "*"),
                AggExpr::new(AggFunc::Sum, "value"),
            ],
            pool.operator("aggregate").unwrap(),
        )
        .unwrap();
        let output = aggregate.next_batch().unwrap().unwrap();
        let keys = output.column(0).as_string::<i32>();
        let counts = output
            .column(1)
            .as_primitive::<arrow::datatypes::Int64Type>();
        let sums = output.column(2).as_primitive::<Int64Type>();
        let actual = (0..output.num_rows())
            .map(|row| {
                (
                    (!keys.is_null(row)).then(|| keys.value(row).to_owned()),
                    (
                        counts.value(row),
                        (!sums.is_null(row)).then(|| sums.value(row)),
                    ),
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(actual[&Some("a".to_owned())], (3, Some(3)));
        assert_eq!(actual[&Some("b".to_owned())], (1, Some(10)));
        assert_eq!(actual[&Some("c".to_owned())], (2, Some(4000)));
        assert_eq!(actual[&None], (1, Some(100)));
        drop(output);
        drop(aggregate);
        assert_eq!(pool.snapshot().current_bytes, 0);

        // Dictionary keys take the same path with the dictionary as the table.
        let schema = Arc::new(Schema::new(vec![
            Field::new(
                "group_key",
                DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8)),
                true,
            ),
            Field::new("value", DataType::Int64, true),
        ]));
        let batch = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(Int32DictionaryArray::new(
                    Int32Array::from(vec![Some(1), Some(0), Some(1), None]),
                    Arc::new(StringArray::from(vec!["x", "y"])),
                )),
                Arc::new(Int64Array::from(vec![Some(5), Some(6), Some(7), Some(8)])),
            ],
        )
        .unwrap();
        let mut aggregate = HashAggregate::new(
            Box::new(Input::new(batch)),
            vec!["group_key".into()],
            vec![
                AggExpr::new(AggFunc::Count, "*"),
                AggExpr::new(AggFunc::Sum, "value"),
            ],
        )
        .unwrap();
        let output = aggregate.next_batch().unwrap().unwrap();
        let sums = output.column(2).as_primitive::<Int64Type>();
        let keys = output.column(0);
        let by_key = (0..output.num_rows())
            .map(|row| (extract_key(keys, row), sums.value(row)))
            .collect::<std::collections::HashMap<_, _>>();
        assert_eq!(by_key[&GroupKey::Utf8(Arc::from("y"))], 12);
        assert_eq!(by_key[&GroupKey::Utf8(Arc::from("x"))], 6);
        assert_eq!(by_key[&GroupKey::Null], 8);
    }

    #[test]
    fn folded_string_groups_match_the_row_path_for_every_vectorised_function() {
        // SUM, MIN, MAX and AVG over integers and floats, COUNT(*) and
        // COUNT(column), a string key with a null, values with nulls, two
        // batches — folded per code and compared with hand-computed results.
        let make = |keys: Vec<Option<&str>>, ints: Vec<Option<i64>>, floats: Vec<Option<f64>>| {
            RecordBatch::try_from_iter(vec![
                ("k", Arc::new(StringArray::from(keys)) as ArrayRef),
                ("i", Arc::new(Int64Array::from(ints)) as ArrayRef),
                ("f", Arc::new(Float64Array::from(floats)) as ArrayRef),
            ])
            .unwrap()
        };
        let mut input = Input::new(make(
            vec![Some("a"), Some("b"), None, Some("a")],
            vec![Some(4), Some(-2), Some(9), None],
            vec![Some(1.5), None, Some(2.0), Some(0.5)],
        ));
        input.batches.push_back(make(
            vec![Some("b"), Some("a"), None],
            vec![Some(10), Some(6), Some(1)],
            vec![Some(-3.0), Some(2.5), None],
        ));
        let pool = QueryMemoryPool::new("folded-groups", 1024 * 1024).unwrap();
        let mut aggregate = HashAggregate::new_with_memory(
            Box::new(input),
            vec!["k".into()],
            vec![
                AggExpr::new(AggFunc::Count, "*"),
                AggExpr::new(AggFunc::Count, "i"),
                AggExpr::new(AggFunc::Sum, "i"),
                AggExpr::new(AggFunc::Min, "i"),
                AggExpr::new(AggFunc::Max, "i"),
                AggExpr::new(AggFunc::Sum, "f"),
                AggExpr::new(AggFunc::Min, "f"),
                AggExpr::new(AggFunc::Max, "f"),
                AggExpr::new(AggFunc::Avg, "f"),
                AggExpr::new(AggFunc::Avg, "i"),
            ],
            pool.operator("aggregate").unwrap(),
        )
        .unwrap();
        let output = aggregate.next_batch().unwrap().unwrap();
        let keys = output.column(0).as_string::<i32>();
        let row_of = |key: Option<&str>| {
            (0..output.num_rows())
                .find(|row| (!keys.is_null(*row)).then(|| keys.value(*row)) == key)
                .unwrap()
        };
        let i64_at =
            |col: usize, row: usize| output.column(col).as_primitive::<Int64Type>().value(row);
        let f64_at =
            |col: usize, row: usize| output.column(col).as_primitive::<Float64Type>().value(row);

        let a = row_of(Some("a"));
        assert_eq!((i64_at(1, a), i64_at(2, a)), (3, 2));
        assert_eq!((i64_at(3, a), i64_at(4, a), i64_at(5, a)), (10, 4, 6));
        assert_eq!(
            (f64_at(6, a), f64_at(7, a), f64_at(8, a), f64_at(9, a)),
            (4.5, 0.5, 2.5, 1.5)
        );
        assert_eq!(f64_at(10, a), 5.0);
        let b = row_of(Some("b"));
        assert_eq!((i64_at(1, b), i64_at(2, b)), (2, 2));
        assert_eq!((i64_at(3, b), i64_at(4, b), i64_at(5, b)), (8, -2, 10));
        assert_eq!(
            (f64_at(6, b), f64_at(7, b), f64_at(8, b), f64_at(9, b)),
            (-3.0, -3.0, -3.0, -3.0)
        );
        assert_eq!(f64_at(10, b), 4.0);
        let n = row_of(None);
        assert_eq!((i64_at(1, n), i64_at(2, n)), (2, 2));
        assert_eq!((i64_at(3, n), i64_at(4, n), i64_at(5, n)), (10, 1, 9));
        assert_eq!(
            (f64_at(6, n), f64_at(7, n), f64_at(8, n), f64_at(9, n)),
            (2.0, 2.0, 2.0, 2.0)
        );
        assert_eq!(f64_at(10, n), 5.0);
        drop(output);
        drop(aggregate);
        assert_eq!(pool.snapshot().current_bytes, 0);
    }

    #[test]
    fn two_string_keys_fold_through_combined_codes() {
        let make = |a: Vec<Option<&str>>, b: Vec<Option<&str>>, v: Vec<Option<i64>>| {
            RecordBatch::try_from_iter(vec![
                ("country", Arc::new(StringArray::from(a)) as ArrayRef),
                ("industry", Arc::new(StringArray::from(b)) as ArrayRef),
                ("actions", Arc::new(Int64Array::from(v)) as ArrayRef),
            ])
            .unwrap()
        };
        let mut input = Input::new(make(
            vec![Some("IN"), Some("IN"), Some("DE"), None],
            vec![Some("tech"), Some("bank"), Some("tech"), None],
            vec![Some(1), Some(2), Some(4), Some(8)],
        ));
        input.batches.push_back(make(
            vec![Some("DE"), Some("IN"), None],
            vec![Some("tech"), Some("tech"), Some("tech")],
            vec![Some(16), Some(32), Some(64)],
        ));
        let mut aggregate = HashAggregate::new(
            Box::new(input),
            vec!["country".into(), "industry".into()],
            vec![
                AggExpr::new(AggFunc::Count, "*"),
                AggExpr::new(AggFunc::Sum, "actions"),
            ],
        )
        .unwrap();
        let output = aggregate.next_batch().unwrap().unwrap();
        let countries = output.column(0).as_string::<i32>();
        let industries = output.column(1).as_string::<i32>();
        let counts = output
            .column(2)
            .as_primitive::<arrow::datatypes::Int64Type>();
        let sums = output.column(3).as_primitive::<Int64Type>();
        let actual = (0..output.num_rows())
            .map(|row| {
                (
                    (
                        (!countries.is_null(row)).then(|| countries.value(row).to_owned()),
                        (!industries.is_null(row)).then(|| industries.value(row).to_owned()),
                    ),
                    (counts.value(row), sums.value(row)),
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(actual.len(), 5);
        assert_eq!(actual[&(Some("IN".into()), Some("tech".into()))], (2, 33));
        assert_eq!(actual[&(Some("IN".into()), Some("bank".into()))], (1, 2));
        assert_eq!(actual[&(Some("DE".into()), Some("tech".into()))], (2, 20));
        assert_eq!(actual[&(None, None)], (1, 8));
        assert_eq!(actual[&(None, Some("tech".into()))], (1, 64));
    }

    #[test]
    fn rejects_nonnumeric_sum_instead_of_silently_returning_zero() {
        let schema = Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Utf8,
            false,
        )]));
        let batch =
            RecordBatch::try_new(schema, vec![Arc::new(StringArray::from(vec!["a"]))]).unwrap();
        let result = HashAggregate::new(
            Box::new(Input::new(batch)),
            Vec::new(),
            vec![AggExpr::new(AggFunc::Sum, "value")],
        );
        assert!(
            matches!(result, Err(KaveonError::Execution(message)) if message.contains("numeric"))
        );
    }

    #[test]
    fn utf8_min_max_are_lexical_null_ignoring_and_mergeable() {
        let schema = Arc::new(Schema::new(vec![Field::new("value", DataType::Utf8, true)]));
        let batch = RecordBatch::try_new(
            schema,
            vec![Arc::new(StringArray::from(vec![
                Some("zebra"),
                None,
                Some("éclair"),
                Some("apple"),
            ]))],
        )
        .unwrap();
        let mut aggregate = HashAggregate::new(
            Box::new(Input::new(batch)),
            Vec::new(),
            vec![
                AggExpr::new(AggFunc::Min, "value"),
                AggExpr::new(AggFunc::Max, "value"),
            ],
        )
        .unwrap();
        let output = aggregate.next_batch().unwrap().unwrap();
        assert_eq!(output.schema().field(0).data_type(), &DataType::Utf8);
        assert_eq!(output.column(0).as_string::<i32>().value(0), "apple");
        assert_eq!(output.column(1).as_string::<i32>().value(0), "éclair");

        let mut left = AggregateState::Utf8Min(Some("zebra".into()));
        let right = AggregateState::Utf8Min(Some("apple".into()));
        left.merge(&right).unwrap();
        assert_eq!(left.utf8_result().unwrap().as_deref(), Some("apple"));
        let encoded = encode_aggregate_states(&[
            AggregateState::Utf8Min(Some("apple".into())),
            AggregateState::Utf8Max(Some("éclair".into())),
        ])
        .unwrap();
        assert_eq!(
            decode_aggregate_states(&encoded).unwrap(),
            vec![
                AggregateState::Utf8Min(Some("apple".into())),
                AggregateState::Utf8Max(Some("éclair".into())),
            ]
        );
    }

    #[test]
    fn utf8_view_min_max_and_group_keys_use_logical_text_values() {
        let schema = Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Utf8View,
            true,
        )]));
        let batch = RecordBatch::try_new(
            schema,
            vec![Arc::new(StringViewArray::from(vec![
                "west", "east", "west",
            ]))],
        )
        .unwrap();
        let mut aggregate = HashAggregate::new(
            Box::new(Input::new(batch)),
            vec!["value".into()],
            vec![AggExpr::new(AggFunc::Count, "*")],
        )
        .unwrap();
        let output = aggregate.next_batch().unwrap().unwrap();
        assert_eq!(output.schema().field(0).data_type(), &DataType::Utf8);
        let mut keys = output
            .column(0)
            .as_string::<i32>()
            .iter()
            .flatten()
            .collect::<Vec<_>>();
        keys.sort_unstable();
        assert_eq!(keys, vec!["east", "west"]);
    }

    #[test]
    fn numeric_min_max_preserve_input_types_and_ignore_nulls() {
        let batch = RecordBatch::try_from_iter(vec![
            (
                "small",
                Arc::new(Int32Array::from(vec![Some(3), None, Some(-7), Some(9)])) as ArrayRef,
            ),
            (
                "large",
                Arc::new(UInt64Array::from(vec![Some(9), None, Some(2), Some(18)])) as ArrayRef,
            ),
        ])
        .unwrap();
        let mut aggregate = HashAggregate::new(
            Box::new(Input::new(batch)),
            Vec::new(),
            vec![
                AggExpr::new(AggFunc::Min, "small"),
                AggExpr::new(AggFunc::Max, "small"),
                AggExpr::new(AggFunc::Min, "large"),
                AggExpr::new(AggFunc::Max, "large"),
            ],
        )
        .unwrap();
        let output = aggregate.next_batch().unwrap().unwrap();
        assert_eq!(output.schema().field(0).data_type(), &DataType::Int32);
        assert_eq!(output.schema().field(1).data_type(), &DataType::Int32);
        assert_eq!(output.schema().field(2).data_type(), &DataType::UInt64);
        assert_eq!(output.schema().field(3).data_type(), &DataType::UInt64);
        assert_eq!(output.column(0).as_primitive::<Int32Type>().value(0), -7);
        assert_eq!(output.column(1).as_primitive::<Int32Type>().value(0), 9);
        assert_eq!(
            output
                .column(2)
                .as_primitive::<arrow::datatypes::UInt64Type>()
                .value(0),
            2
        );
        assert_eq!(
            output
                .column(3)
                .as_primitive::<arrow::datatypes::UInt64Type>()
                .value(0),
            18
        );
    }

    #[test]
    fn distinct_min_max_are_valid_and_match_regular_extrema() {
        let batch = RecordBatch::try_from_iter(vec![(
            "value",
            Arc::new(Int64Array::from(vec![
                Some(4),
                Some(2),
                Some(4),
                None,
                Some(9),
            ])) as ArrayRef,
        )])
        .unwrap();
        let mut aggregate = HashAggregate::new(
            Box::new(Input::new(batch)),
            Vec::new(),
            vec![
                AggExpr::new(AggFunc::Min, "value").distinct(),
                AggExpr::new(AggFunc::Max, "value").distinct(),
            ],
        )
        .unwrap();
        let output = aggregate.next_batch().unwrap().unwrap();
        assert_eq!(output.column(0).as_primitive::<Int64Type>().value(0), 2);
        assert_eq!(output.column(1).as_primitive::<Int64Type>().value(0), 9);
    }

    #[test]
    fn count_distinct_remains_exact_across_many_partial_states() {
        let mut partials = Vec::new();
        for partition in 0..8_u64 {
            let mut state = AggregateState::CountDistinct(DistinctSet::new());
            for value in 0..25_000_u64 {
                state
                    .update_distinct(AggregateValue::UInt64(value + (partition % 2) * 20_000))
                    .unwrap();
            }
            partials.push(state);
        }
        let mut merged = partials.remove(0);
        for partial in partials {
            merged.merge(&partial).unwrap();
        }
        assert_eq!(merged.count_result().unwrap(), 45_000);
    }

    #[test]
    fn empty_global_aggregate_returns_zero_count_and_null_sum() {
        let schema = Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Int64,
            true,
        )]));
        let mut aggregate = HashAggregate::new(
            Box::new(Input::new(RecordBatch::new_empty(schema))),
            Vec::new(),
            vec![
                AggExpr::new(AggFunc::Count, "*"),
                AggExpr::new(AggFunc::Sum, "value"),
            ],
        )
        .unwrap();
        let result = aggregate.next_batch().unwrap().unwrap();
        assert_eq!(
            result
                .column(0)
                .as_primitive::<arrow::datatypes::Int64Type>()
                .value(0),
            0
        );
        assert!(result.column(1).is_null(0));
    }

    #[test]
    fn global_integer_folds_preserve_sum_avg_min_max_and_nulls() {
        let schema = Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Int64,
            true,
        )]));
        let batch = |values| {
            RecordBatch::try_new(
                Arc::clone(&schema),
                vec![Arc::new(Int64Array::from(values))],
            )
            .unwrap()
        };
        let input = Input {
            schema: Arc::clone(&schema),
            batches: VecDeque::from([
                batch(vec![Some(10), None]),
                batch(vec![Some(-5), Some(20)]),
                batch(vec![None, None]),
            ]),
        };
        let mut aggregate = HashAggregate::new(
            Box::new(input),
            Vec::new(),
            vec![
                AggExpr::new(AggFunc::Sum, "value"),
                AggExpr::new(AggFunc::Avg, "value"),
                AggExpr::new(AggFunc::Min, "value"),
                AggExpr::new(AggFunc::Max, "value"),
            ],
        )
        .unwrap();
        let result = aggregate.next_batch().unwrap().unwrap();

        assert_eq!(result.column(0).as_primitive::<Int64Type>().value(0), 25);
        assert_eq!(
            result.column(1).as_primitive::<Float64Type>().value(0),
            25.0 / 3.0
        );
        assert_eq!(result.column(2).as_primitive::<Int64Type>().value(0), -5);
        assert_eq!(result.column(3).as_primitive::<Int64Type>().value(0), 20);
    }

    #[test]
    fn statistical_aggregates_use_welford_and_trino_null_rules() {
        let schema = Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Float64,
            true,
        )]));
        let expressions = vec![
            AggExpr::new(AggFunc::StddevPop, "value"),
            AggExpr::new(AggFunc::StddevSamp, "value"),
            AggExpr::new(AggFunc::VariancePop, "value"),
            AggExpr::new(AggFunc::VarianceSamp, "value"),
        ];
        let data = RecordBatch::try_new(
            schema.clone(),
            vec![Arc::new(Float64Array::from(vec![
                Some(1_000_000_000_000.0),
                Some(1_000_000_000_001.0),
                Some(1_000_000_000_002.0),
                None,
            ]))],
        )
        .unwrap();
        let mut aggregate =
            HashAggregate::new(Box::new(Input::new(data)), Vec::new(), expressions.clone())
                .unwrap();
        let result = aggregate.next_batch().unwrap().unwrap();
        assert_eq!(
            result
                .schema()
                .fields()
                .iter()
                .map(|field| field.data_type())
                .collect::<Vec<_>>(),
            vec![&DataType::Float64; 4]
        );
        let values = result
            .columns()
            .iter()
            .map(|array| array.as_primitive::<Float64Type>().value(0))
            .collect::<Vec<_>>();
        assert!((values[0] - (2.0_f64 / 3.0).sqrt()).abs() < 1e-12);
        assert!((values[1] - 1.0).abs() < 1e-12);
        assert!((values[2] - (2.0_f64 / 3.0)).abs() < 1e-12);
        assert!((values[3] - 1.0).abs() < 1e-12);

        for (values, expect_pop_stddev, expect_sample_null) in [
            (vec![Some(7.0)], Some(0.0), true),
            (Vec::<Option<f64>>::new(), None, true),
            (vec![None, None], None, true),
        ] {
            let batch =
                RecordBatch::try_new(schema.clone(), vec![Arc::new(Float64Array::from(values))])
                    .unwrap();
            let mut aggregate =
                HashAggregate::new(Box::new(Input::new(batch)), Vec::new(), expressions.clone())
                    .unwrap();
            let result = aggregate.next_batch().unwrap().unwrap();
            match expect_pop_stddev {
                Some(expected) => {
                    assert_eq!(
                        result.column(0).as_primitive::<Float64Type>().value(0),
                        expected
                    );
                    assert_eq!(result.column(2).as_primitive::<Float64Type>().value(0), 0.0);
                }
                None => {
                    assert!(result.column(0).is_null(0));
                    assert!(result.column(2).is_null(0));
                }
            }
            assert_eq!(result.column(1).is_null(0), expect_sample_null);
            assert!(result.column(3).is_null(0));
        }
    }

    #[test]
    fn statistical_distinct_aggregates_deduplicate_nulls_and_values() {
        assert!(
            std::mem::size_of::<AggregateState>() <= 128,
            "aggregate state inline size must remain within its 128-byte reservation"
        );
        let schema = Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Float64,
            true,
        )]));
        let data = RecordBatch::try_new(
            schema,
            vec![Arc::new(Float64Array::from(vec![
                Some(1.0),
                Some(1.0),
                Some(2.0),
                Some(3.0),
                None,
            ]))],
        )
        .unwrap();
        let expressions = [
            AggFunc::StddevPop,
            AggFunc::StddevSamp,
            AggFunc::VariancePop,
            AggFunc::VarianceSamp,
        ]
        .into_iter()
        .map(|function| AggExpr::new(function, "value").distinct())
        .collect();
        let mut aggregate =
            HashAggregate::new(Box::new(Input::new(data)), Vec::new(), expressions).unwrap();
        let result = aggregate.next_batch().unwrap().unwrap();
        assert_eq!(
            result
                .schema()
                .fields()
                .iter()
                .map(|field| field.data_type())
                .collect::<Vec<_>>(),
            vec![&DataType::Float64; 4]
        );
        let value = |index| result.column(index).as_primitive::<Float64Type>().value(0);
        assert!((value(0) - (2.0_f64 / 3.0).sqrt()).abs() < 1e-12);
        assert!((value(1) - 1.0).abs() < 1e-12);
        assert!((value(2) - (2.0_f64 / 3.0)).abs() < 1e-12);
        assert!((value(3) - 1.0).abs() < 1e-12);
    }

    #[test]
    fn statistical_distinct_partials_merge_and_round_trip_exact_sets() {
        let expression = AggExpr::new(AggFunc::VarianceSamp, "value").distinct();
        let mut left = AggregateState::new(&expression);
        left.update_distinct(AggregateValue::Float64Bits(1.0_f64.to_bits()))
            .unwrap();
        left.update_distinct(AggregateValue::Float64Bits(1.0_f64.to_bits()))
            .unwrap();
        left.update_distinct(AggregateValue::Float64Bits(2.0_f64.to_bits()))
            .unwrap();
        let mut right = AggregateState::new(&expression);
        right
            .update_distinct(AggregateValue::Float64Bits(2.0_f64.to_bits()))
            .unwrap();
        right
            .update_distinct(AggregateValue::Float64Bits(3.0_f64.to_bits()))
            .unwrap();

        let left = decode_aggregate_states(&encode_aggregate_states(&[left]).unwrap())
            .unwrap()
            .remove(0);
        let right = decode_aggregate_states(&encode_aggregate_states(&[right]).unwrap())
            .unwrap()
            .remove(0);
        let mut merged = left;
        merged.merge(&right).unwrap();

        assert!((merged.numeric_result().unwrap().unwrap() - 1.0).abs() < 1e-12);
        let AggregateState::MomentsDistinct(state) = merged else {
            panic!("expected a DISTINCT statistical state");
        };
        assert_eq!(state.count, 3);
        assert_eq!(state.values.len(), 3);
    }

    #[test]
    fn statistical_partial_states_merge_stably_and_round_trip() {
        let expression = AggExpr::new(AggFunc::VarianceSamp, "value");
        let mut left = AggregateState::new(&expression);
        left.update_numeric(1_000_000_000_000.0).unwrap();
        left.update_numeric(1_000_000_000_001.0).unwrap();
        let mut right = AggregateState::new(&expression);
        right.update_numeric(1_000_000_000_002.0).unwrap();

        let left = decode_aggregate_states(&encode_aggregate_states(&[left]).unwrap())
            .unwrap()
            .remove(0);
        let right = decode_aggregate_states(&encode_aggregate_states(&[right]).unwrap())
            .unwrap()
            .remove(0);
        let mut merged = left;
        merged.merge(&right).unwrap();

        assert!((merged.numeric_result().unwrap().unwrap() - 1.0).abs() < 1e-12);
        let mut wrong_kind = AggregateState::new(&AggExpr::new(AggFunc::StddevSamp, "value"));
        wrong_kind.update_numeric(1.0).unwrap();
        assert!(merged.merge(&wrong_kind).is_err());
    }

    #[test]
    fn average_state_merges_weighted_partials() {
        let expression = AggExpr::new(AggFunc::Avg, "value");
        let mut left = AggregateState::new(&expression);
        left.update_numeric(10.0).unwrap();
        left.update_numeric(20.0).unwrap();
        let mut right = AggregateState::new(&expression);
        right.update_numeric(100.0).unwrap();

        left.merge(&right).unwrap();

        assert_eq!(left.numeric_result().unwrap(), Some(130.0 / 3.0));
    }

    #[test]
    fn floating_partial_merge_rejects_count_overflow_without_mutating_state() {
        let mut sum = AggregateState::Sum {
            sum: 4.5,
            count: u64::MAX,
        };
        let sum_partial = AggregateState::Sum { sum: 1.0, count: 1 };
        assert!(sum.merge(&sum_partial).is_err());
        assert_eq!(
            sum,
            AggregateState::Sum {
                sum: 4.5,
                count: u64::MAX,
            }
        );

        let mut avg = AggregateState::Avg {
            sum: 8.0,
            count: u64::MAX,
        };
        let avg_partial = AggregateState::Avg { sum: 2.0, count: 1 };
        assert!(avg.merge(&avg_partial).is_err());
        assert_eq!(
            avg,
            AggregateState::Avg {
                sum: 8.0,
                count: u64::MAX,
            }
        );

        let mut count = AggregateState::Count(u64::MAX);
        assert!(count.merge(&AggregateState::Count(1)).is_err());
        assert_eq!(count, AggregateState::Count(u64::MAX));
    }

    #[test]
    fn distinct_count_state_unions_overlapping_partials() {
        let expression = AggExpr::new(AggFunc::Count, "value").distinct();
        let mut left = AggregateState::new(&expression);
        left.update_distinct(AggregateValue::Utf8("a".into()))
            .unwrap();
        left.update_distinct(AggregateValue::Utf8("b".into()))
            .unwrap();
        let mut right = AggregateState::new(&expression);
        right
            .update_distinct(AggregateValue::Utf8("b".into()))
            .unwrap();
        right
            .update_distinct(AggregateValue::Utf8("c".into()))
            .unwrap();

        left.merge(&right).unwrap();

        assert_eq!(left.count_result().unwrap(), 3);
    }

    #[test]
    fn distinct_state_merge_preserves_duplicates_ignores_empty_and_rejects_null_state() {
        let mut left = AggregateState::CountDistinct(DistinctSet::from([
            AggregateValue::Int64(7),
            AggregateValue::Int64(11),
        ]));
        let right = AggregateState::CountDistinct(DistinctSet::from([
            AggregateValue::Int64(7),
            AggregateValue::Int64(13),
        ]));
        left.merge(&right).unwrap();
        assert_eq!(left.count_result().unwrap(), 3);

        let empty = AggregateState::CountDistinct(DistinctSet::new());
        left.merge(&empty).unwrap();
        assert_eq!(left.count_result().unwrap(), 3);

        let malformed = AggregateState::CountDistinct(DistinctSet::from([AggregateValue::Null]));
        assert!(left.merge(&malformed).is_err());
    }

    #[test]
    fn aggregate_states_reject_incompatible_merges() {
        let mut count = AggregateState::new(&AggExpr::new(AggFunc::Count, "*"));
        let sum = AggregateState::new(&AggExpr::new(AggFunc::Sum, "value"));

        let result = count.merge(&sum);

        assert!(
            matches!(result, Err(KaveonError::Execution(message)) if message.contains("incompatible"))
        );
    }

    #[test]
    fn aggregate_state_arrow_stream_round_trips_every_state_kind() {
        let distinct = AHashSet::from([
            AggregateValue::Bool(true),
            AggregateValue::Int32(-7),
            AggregateValue::Int64(9),
            AggregateValue::Utf8("east".into()),
            AggregateValue::Float64Bits((-0.0_f64).to_bits()),
        ]);
        let states = vec![
            AggregateState::Sum {
                sum: 12.5,
                count: 3,
            },
            AggregateState::Count(4),
            AggregateState::Min(None),
            AggregateState::Max(Some(99.0)),
            AggregateState::Avg {
                sum: 130.0,
                count: 3,
            },
            AggregateState::CountDistinct(distinct),
        ];

        let encoded = encode_aggregate_states(&states).unwrap();
        let decoded = decode_aggregate_states(&encoded).unwrap();

        assert_eq!(decoded, states);
    }

    #[test]
    fn decoded_average_merges_with_weighted_count() {
        let left = AggregateState::Avg {
            sum: 30.0,
            count: 2,
        };
        let right = AggregateState::Avg {
            sum: 100.0,
            count: 1,
        };
        let mut decoded_left = decode_aggregate_states(&encode_aggregate_states(&[left]).unwrap())
            .unwrap()
            .remove(0);
        let decoded_right = decode_aggregate_states(&encode_aggregate_states(&[right]).unwrap())
            .unwrap()
            .remove(0);

        decoded_left.merge(&decoded_right).unwrap();

        assert_eq!(decoded_left.numeric_result().unwrap(), Some(130.0 / 3.0));
    }

    #[test]
    fn decoded_distinct_states_union_exact_values() {
        let left = AggregateState::CountDistinct(DistinctSet::from([
            AggregateValue::Utf8("a".into()),
            AggregateValue::Utf8("b".into()),
        ]));
        let right = AggregateState::CountDistinct(DistinctSet::from([
            AggregateValue::Utf8("b".into()),
            AggregateValue::Utf8("c".into()),
        ]));
        let mut decoded_left = decode_aggregate_states(&encode_aggregate_states(&[left]).unwrap())
            .unwrap()
            .remove(0);
        let decoded_right = decode_aggregate_states(&encode_aggregate_states(&[right]).unwrap())
            .unwrap()
            .remove(0);

        decoded_left.merge(&decoded_right).unwrap();

        assert_eq!(decoded_left.count_result().unwrap(), 3);
    }

    #[test]
    fn rejects_incompatible_aggregate_state_arrow_schema() {
        let schema = Arc::new(Schema::new(vec![Field::new(
            "state_kind",
            DataType::UInt8,
            false,
        )]));
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![Arc::new(UInt8Array::from(vec![STATE_COUNT]))],
        )
        .unwrap();
        let mut bytes = Vec::new();
        {
            let mut writer = StreamWriter::try_new(&mut bytes, &schema).unwrap();
            writer.write(&batch).unwrap();
            writer.finish().unwrap();
        }

        let result = decode_aggregate_states(&bytes);

        assert!(
            matches!(result, Err(KaveonError::Execution(message)) if message.contains("incompatible"))
        );
    }

    fn grouped_state(
        key: AggregateValue,
        average: (f64, u64),
        distinct: &[&str],
    ) -> GroupedAggregateState {
        GroupedAggregateState {
            group_keys: vec![key],
            states: vec![
                AggregateState::Avg {
                    sum: average.0,
                    count: average.1,
                },
                AggregateState::CountDistinct(
                    distinct
                        .iter()
                        .map(|value| AggregateValue::Utf8((*value).into()))
                        .collect(),
                ),
            ],
        }
    }

    #[test]
    fn grouped_state_arrow_encoding_round_trips_null_keys_in_any_order() {
        let first = grouped_state(AggregateValue::Utf8("west".into()), (30.0, 2), &["a", "b"]);
        let second = grouped_state(AggregateValue::Null, (5.0, 1), &["c"]);

        let forward = encode_grouped_aggregate_states(&[first.clone(), second.clone()]).unwrap();
        let reverse = encode_grouped_aggregate_states(&[second, first]).unwrap();

        // Input order is preserved rather than canonicalised; both encodings
        // decode to the same groups.
        assert_ne!(forward, reverse);
        let mut forward_groups = decode_grouped_aggregate_states(&forward).unwrap();
        let mut reverse_groups = decode_grouped_aggregate_states(&reverse).unwrap();
        forward_groups.sort_by_key(|group| format!("{:?}", group.group_keys));
        reverse_groups.sort_by_key(|group| format!("{:?}", group.group_keys));
        assert_eq!(forward_groups, reverse_groups);
        let decoded = forward_groups;
        assert_eq!(decoded.len(), 2);
        assert!(
            decoded
                .iter()
                .any(|group| group.group_keys == vec![AggregateValue::Null])
        );
    }

    #[test]
    fn grouped_merge_preserves_weighted_average_and_exact_distinct_union() {
        let partials = vec![
            grouped_state(AggregateValue::Utf8("west".into()), (30.0, 2), &["a", "b"]),
            grouped_state(AggregateValue::Utf8("west".into()), (90.0, 1), &["b", "c"]),
            grouped_state(AggregateValue::Utf8("east".into()), (20.0, 1), &["z"]),
        ];

        let merged = merge_grouped_aggregate_states(partials).unwrap();
        let finalized = finalize_grouped_aggregate_states(&merged).unwrap();
        let west = finalized
            .iter()
            .find(|group| group.group_keys == vec![AggregateValue::Utf8("west".into())])
            .unwrap();

        assert_eq!(
            west.values,
            vec![
                FinalAggregateValue::Numeric(Some(40.0)),
                FinalAggregateValue::Count(3),
            ]
        );
    }

    #[test]
    fn grouped_count_distinct_exchange_unions_duplicates_nulls_and_empty_partitions() {
        let mut first = AggregateState::new(&AggExpr::new(AggFunc::Count, "country").distinct());
        first
            .update_distinct(AggregateValue::Utf8("Japan".into()))
            .unwrap();
        first
            .update_distinct(AggregateValue::Utf8("Brazil".into()))
            .unwrap();
        first.update_distinct(AggregateValue::Null).unwrap();

        let mut second = AggregateState::new(&AggExpr::new(AggFunc::Count, "country").distinct());
        second
            .update_distinct(AggregateValue::Utf8("Brazil".into()))
            .unwrap();
        second
            .update_distinct(AggregateValue::Utf8("Kenya".into()))
            .unwrap();

        let mut partials = [first, second]
            .into_iter()
            .map(|state| GroupedAggregateState {
                group_keys: vec![AggregateValue::Utf8("all".into())],
                states: vec![state],
            })
            .map(|group| {
                let encoded = encode_grouped_aggregate_states(&[group]).unwrap();
                decode_grouped_aggregate_states(&encoded).unwrap().remove(0)
            })
            .collect::<Vec<_>>();

        // A third worker with no matching rows contributes an empty exchange
        // payload; the merge must still produce the same exact result.
        let empty_partition =
            decode_grouped_aggregate_states(&encode_grouped_aggregate_states(&[]).unwrap())
                .unwrap();
        partials.extend(empty_partition);

        let merged = merge_grouped_aggregate_states(partials).unwrap();
        let finalized = finalize_grouped_aggregate_states(&merged).unwrap();
        let result = finalized
            .iter()
            .find(|group| group.group_keys == vec![AggregateValue::Utf8("all".into())])
            .unwrap();
        assert_eq!(result.values, vec![FinalAggregateValue::Count(3)]);
    }

    #[test]
    fn grouped_state_rejects_incompatible_accumulator_layouts() {
        let groups = vec![
            GroupedAggregateState {
                group_keys: vec![AggregateValue::Int64(1)],
                states: vec![AggregateState::Count(1)],
            },
            GroupedAggregateState {
                group_keys: vec![AggregateValue::Int64(2)],
                states: vec![AggregateState::Avg { sum: 2.0, count: 1 }],
            },
        ];

        assert!(encode_grouped_aggregate_states(&groups).is_err());
        assert!(merge_grouped_aggregate_states(groups).is_err());
    }

    #[test]
    fn string_group_keys_are_interned_per_batch() {
        // Plain UTF-8: one table entry per distinct value, codes per row, a
        // null row carries the null code, and every row of a value shares
        // the same text allocation.
        let plain: ArrayRef = Arc::new(StringArray::from(vec![
            Some("India"),
            Some("Germany"),
            None,
            Some("India"),
        ]));
        let prepared = prepare_keys(&plain);
        let PreparedKeys::Coded { codes, table } = &prepared else {
            panic!("string columns are coded");
        };
        assert_eq!(codes, &vec![0, 1, NULL_CODE, 0]);
        assert_eq!(table.len(), 2);
        assert_eq!(prepared.key(0), GroupKey::Utf8(Arc::from("India")));
        assert_eq!(prepared.key(2), GroupKey::Null);
        let (GroupKey::Utf8(first), GroupKey::Utf8(again)) = (prepared.key(0), prepared.key(3))
        else {
            panic!("string keys");
        };
        assert!(Arc::ptr_eq(&first, &again));

        // Dictionary-encoded UTF-8: the dictionary is the table, the keys are
        // the codes, so nothing is hashed per row at all.
        let dictionary: ArrayRef = Arc::new(Int32DictionaryArray::new(
            Int32Array::from(vec![Some(1), Some(0), None, Some(1)]),
            Arc::new(StringArray::from(vec!["Cloud", "On-Premise"])),
        ));
        let prepared = prepare_keys(&dictionary);
        assert_eq!(prepared.key(0), GroupKey::Utf8(Arc::from("On-Premise")));
        assert_eq!(prepared.key(1), GroupKey::Utf8(Arc::from("Cloud")));
        assert_eq!(prepared.key(2), GroupKey::Null);

        // A dictionary value no row uses is not a group (a filtered batch
        // keeps the whole dictionary). Aggregate through the operator.
        let unused: ArrayRef = Arc::new(Int32DictionaryArray::new(
            Int32Array::from(vec![Some(2), Some(2)]),
            Arc::new(StringArray::from(vec!["Cloud", "Hybrid", "On-Premise"])),
        ));
        let prepared = prepare_keys(&unused);
        let PreparedKeys::Coded { table, .. } = &prepared else {
            panic!("dictionary strings are coded");
        };
        assert!(matches!(table[0], GroupKey::Null));
        assert!(matches!(table[1], GroupKey::Null));
        assert_eq!(prepared.key(0), GroupKey::Utf8(Arc::from("On-Premise")));
        let batch = RecordBatch::try_from_iter(vec![
            ("deployment", unused),
            (
                "actions",
                Arc::new(Int64Array::from(vec![1, 2])) as ArrayRef,
            ),
        ])
        .unwrap();
        let mut aggregate = HashAggregate::new(
            Box::new(Input::new(batch)),
            vec!["deployment".into()],
            vec![AggExpr::new(AggFunc::Sum, "actions")],
        )
        .unwrap();
        let output = aggregate.next_batch().unwrap().unwrap();
        assert_eq!(output.num_rows(), 1);
        assert_eq!(output.column(0).as_string::<i32>().value(0), "On-Premise");

        // Other types keep the direct path.
        let numbers: ArrayRef = Arc::new(Int64Array::from(vec![7, 8]));
        assert!(matches!(prepare_keys(&numbers), PreparedKeys::Direct(_)));
        assert_eq!(prepare_keys(&numbers).key(1), GroupKey::Int64(8));
    }

    /// One million rows of a skewed integer column, a text column of the
    /// same values, and a two-valued group key, in 8192-row batches.
    fn approximate_input() -> (SchemaRef, Vec<RecordBatch>) {
        let schema = Arc::new(Schema::new(vec![
            Field::new("g", DataType::Int64, false),
            Field::new("v", DataType::Int64, true),
            Field::new("t", DataType::Utf8, true),
        ]));
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut batches = Vec::new();
        let mut row = 0_usize;
        while row < 1_000_000 {
            let rows = (1_000_000 - row).min(8192);
            let mut groups = Vec::with_capacity(rows);
            let mut values = Vec::with_capacity(rows);
            let mut texts = Vec::with_capacity(rows);
            for _ in 0..rows {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                let uniform = (state >> 11) as f64 / (1u64 << 53) as f64;
                // Values 0..=999 999, skewed towards the low end; one row
                // in 64 is null.
                let value = (uniform * uniform * 1_000_000.0) as i64;
                groups.push((row % 2) as i64);
                if state.is_multiple_of(64) {
                    values.push(None);
                    texts.push(None);
                } else {
                    values.push(Some(value));
                    texts.push(Some(format!("v{value}")));
                }
                row += 1;
            }
            batches.push(
                RecordBatch::try_new(
                    schema.clone(),
                    vec![
                        Arc::new(Int64Array::from(groups)),
                        Arc::new(Int64Array::from(values)),
                        Arc::new(StringArray::from(texts)),
                    ],
                )
                .unwrap(),
            );
        }
        (schema, batches)
    }

    fn exact_distinct_and_quantiles(
        batches: &[RecordBatch],
        group: Option<i64>,
    ) -> (u64, Vec<f64>) {
        let mut seen = HashSet::new();
        let mut values = Vec::new();
        for batch in batches {
            let groups = batch.column(0).as_primitive::<Int64Type>();
            let column = batch.column(1).as_primitive::<Int64Type>();
            for row in 0..batch.num_rows() {
                if group.is_some_and(|g| groups.value(row) != g) || column.is_null(row) {
                    continue;
                }
                seen.insert(column.value(row));
                values.push(column.value(row) as f64);
            }
        }
        values.sort_by(f64::total_cmp);
        (seen.len() as u64, values)
    }

    fn rank_of(sorted: &[f64], value: f64) -> f64 {
        sorted.partition_point(|v| *v <= value) as f64 / sorted.len() as f64
    }

    struct Batches {
        schema: SchemaRef,
        batches: VecDeque<RecordBatch>,
    }
    impl BatchOperator for Batches {
        fn schema(&self) -> &SchemaRef {
            &self.schema
        }
        fn next_batch(&mut self) -> Result<Option<RecordBatch>> {
            Ok(self.batches.pop_front())
        }
    }

    fn approximate_expressions() -> Vec<AggExpr> {
        vec![
            AggExpr::new(AggFunc::ApproxDistinct, "v"),
            AggExpr::new(AggFunc::ApproxDistinct, "t"),
            AggExpr::approx_percentile(
                "v",
                Percentiles {
                    fractions: vec![0.5],
                    list: false,
                },
            ),
            AggExpr::approx_percentile(
                "v",
                Percentiles {
                    fractions: vec![0.1, 0.9, 0.99],
                    list: true,
                },
            ),
        ]
    }

    #[test]
    fn approximate_aggregates_are_within_their_stated_error_over_a_million_rows() {
        let (schema, batches) = approximate_input();
        let (exact_distinct, sorted) = exact_distinct_and_quantiles(&batches, None);
        let expressions = approximate_expressions();
        let types = aggregate_output_types(&expressions, &schema).unwrap();
        assert_eq!(
            types,
            vec![
                DataType::Int64,
                DataType::Int64,
                DataType::Int64,
                percentile_output_type(&DataType::Int64, true)
            ]
        );
        let mut aggregate = HashAggregate::new(
            Box::new(Batches {
                schema: schema.clone(),
                batches: batches.iter().cloned().collect(),
            }),
            vec![],
            expressions.clone(),
        )
        .unwrap();
        let result = aggregate.next_batch().unwrap().unwrap();
        let hll_error = HllSketch::default_precision().standard_error();
        let kll_error = KllSketch::default_k().rank_error();
        for column in 0..2 {
            let estimate = result.column(column).as_primitive::<Int64Type>().value(0);
            let relative = (estimate as f64 - exact_distinct as f64).abs() / exact_distinct as f64;
            // Three standard errors: the bound the statement states is one.
            assert!(
                relative <= 3.0 * hll_error,
                "column {column}: estimate {estimate}, exact {exact_distinct}, error {relative}"
            );
        }
        let median = result
            .column(2)
            .as_primitive::<arrow::datatypes::Int64Type>()
            .value(0) as f64;
        assert!(
            (rank_of(&sorted, median) - 0.5).abs() <= kll_error,
            "median {median} has rank {}",
            rank_of(&sorted, median)
        );
        let list = result.column(3).as_list::<i32>().value(0);
        let list = list.as_primitive::<arrow::datatypes::Int64Type>();
        for (index, fraction) in [0.1, 0.9, 0.99].into_iter().enumerate() {
            let rank = rank_of(&sorted, list.value(index) as f64);
            assert!(
                (rank - fraction).abs() <= kll_error,
                "p{fraction}: {} has rank {rank}",
                list.value(index)
            );
        }

        // The grouped path, per group, through the exchange encoding: half
        // the batches as one partial, half as another, merged.
        let grouped = |batches: &[RecordBatch]| -> Vec<GroupedAggregateState> {
            HashAggregate::new(
                Box::new(Batches {
                    schema: schema.clone(),
                    batches: batches.iter().cloned().collect(),
                }),
                vec!["g".into()],
                expressions.clone(),
            )
            .unwrap()
            .into_grouped_states()
            .unwrap()
        };
        let (left, right) = batches.split_at(batches.len() / 2);
        let mut partials = Vec::new();
        for half in [left, right] {
            let encoded = grouped_aggregate_states_to_schema_batch(
                &grouped(half),
                &[DataType::Int64],
                &types,
            )
            .unwrap();
            assert_eq!(
                grouped_aggregate_output_types(&encoded.schema()).unwrap(),
                types
            );
            partials.extend(grouped_aggregate_states_from_batches(&[encoded]).unwrap());
        }
        let merged = merge_grouped_aggregate_states(partials).unwrap();
        assert_eq!(merged.len(), 2);
        let whole = grouped(&batches);
        for group in &merged {
            let AggregateValue::Int64(key) = group.group_keys[0] else {
                panic!("integer key")
            };
            let (exact_distinct, sorted) = exact_distinct_and_quantiles(&batches, Some(key));
            let sequential = whole
                .iter()
                .find(|g| g.group_keys == group.group_keys)
                .unwrap();
            // HyperLogLog registers merge exactly: the two-partial estimate is
            // the sequential one.
            assert_eq!(
                group.states[0].count_result().unwrap(),
                sequential.states[0].count_result().unwrap()
            );
            let estimate = group.states[0].count_result().unwrap();
            let relative = (estimate as f64 - exact_distinct as f64).abs() / exact_distinct as f64;
            assert!(
                relative <= 3.0 * hll_error,
                "group {key}: {estimate} vs {exact_distinct}"
            );
            let finalized = finalize_grouped_aggregate_states(std::slice::from_ref(group)).unwrap();
            let FinalAggregateValue::Numeric(Some(median)) = finalized[0].values[2] else {
                panic!("scalar percentile")
            };
            assert!((rank_of(&sorted, median) - 0.5).abs() <= kll_error);
            let FinalAggregateValue::NumericList(Some(list)) = &finalized[0].values[3] else {
                panic!("list percentile")
            };
            for (value, fraction) in list.iter().zip([0.1, 0.9, 0.99]) {
                let rank = rank_of(&sorted, value.unwrap());
                assert!(
                    (rank - fraction).abs() <= kll_error,
                    "group {key} p{fraction}: rank {rank}"
                );
            }
        }
    }

    #[test]
    fn approximate_aggregates_over_no_values_are_zero_and_null() {
        let schema = Arc::new(Schema::new(vec![Field::new("v", DataType::Int64, true)]));
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![Arc::new(Int64Array::from(vec![None, None]))],
        )
        .unwrap();
        let expressions = approximate_expressions()
            .into_iter()
            .filter(|e| e.column == "v")
            .collect::<Vec<_>>();
        let mut aggregate =
            HashAggregate::new(Box::new(Input::new(batch)), vec![], expressions).unwrap();
        let result = aggregate.next_batch().unwrap().unwrap();
        assert_eq!(
            result
                .column(0)
                .as_primitive::<arrow::datatypes::Int64Type>()
                .value(0),
            0
        );
        assert!(result.column(1).is_null(0));
        assert!(result.column(2).is_null(0));
    }

    #[test]
    fn approx_set_returns_trino_wire_sketch_on_global_and_grouped_paths() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("g", DataType::Int64, false),
            Field::new("v", DataType::Int64, true),
        ]));
        let batch = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(Int64Array::from(vec![1, 1, 2])),
                Arc::new(Int64Array::from(vec![Some(1), Some(2), Some(2)])),
            ],
        )
        .unwrap();
        let mut expected = kaveon_core::trino_hll::TrinoHyperLogLog::default();
        expected.add_i64(1);
        expected.add_i64(2);
        let expected = kaveon_core::sketch::base64_encode(&expected.serialize());

        let mut global = HashAggregate::new(
            Box::new(Input::new(batch.clone())),
            vec![],
            vec![AggExpr::new(AggFunc::ApproxSet, "v")],
        )
        .unwrap();
        let global_result = global.next_batch().unwrap().unwrap();
        assert_eq!(
            global_result.column(0).as_string::<i32>().value(0),
            expected
        );

        let mut grouped = HashAggregate::new(
            Box::new(Input::new(batch)),
            vec!["g".into()],
            vec![AggExpr::new(AggFunc::ApproxSet, "v")],
        )
        .unwrap();
        let grouped_result = grouped.next_batch().unwrap().unwrap();
        let matching = (0..grouped_result.num_rows())
            .find(|row| {
                grouped_result
                    .column(0)
                    .as_primitive::<Int64Type>()
                    .value(*row)
                    == 1
            })
            .expect("group 1");
        assert_eq!(
            grouped_result.column(1).as_string::<i32>().value(matching),
            expected
        );
    }

    #[test]
    fn merge_sketch_partial_exchange_preserves_null_empty_and_overlap() {
        let sketch = |values: &[i64]| {
            let mut h = kaveon_core::trino_hll::TrinoHyperLogLog::default();
            for &v in values {
                h.add_i64(v);
            }
            kaveon_core::sketch::base64_encode(&h.serialize())
        };
        let mut partials = Vec::new();
        for values in [[1, 2], [2, 3]] {
            let batch = RecordBatch::try_from_iter([
                ("g", Arc::new(Int64Array::from(vec![1, 2, 3])) as ArrayRef),
                (
                    "v",
                    Arc::new(arrow::array::StringArray::from(vec![
                        Some(sketch(&values)),
                        Some(sketch(&[])),
                        None,
                    ])) as ArrayRef,
                ),
            ])
            .unwrap();
            let states = HashAggregate::new(
                Box::new(Input::new(batch)),
                vec!["g".into()],
                vec![AggExpr::new(AggFunc::MergeHll, "v")],
            )
            .unwrap()
            .into_grouped_states()
            .unwrap();
            partials.push(
                grouped_aggregate_states_to_schema_batch(
                    &states,
                    &[DataType::Int64],
                    &[DataType::Utf8],
                )
                .unwrap(),
            );
        }
        let decoded = grouped_aggregate_states_from_batches(&partials).unwrap();
        let merged = merge_grouped_aggregate_states(decoded).unwrap();
        let finalized = finalize_grouped_aggregate_states(&merged).unwrap();
        assert_eq!(finalized.len(), 3);
        for expected in [Some(sketch(&[1, 2, 3])), Some(sketch(&[])), None] {
            assert!(
                finalized
                    .iter()
                    .any(|g| g.values == [FinalAggregateValue::Utf8(expected.clone())])
            );
        }
    }

    #[test]
    fn approx_set_decimal_matches_trino_vector_through_partial_exchange() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("g", DataType::Int64, false),
            Field::new("v", DataType::Decimal128(3, 2), true),
        ]));
        let batch = |value| {
            RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int64Array::from(vec![1])),
                    Arc::new(
                        arrow::array::Decimal128Array::from(vec![Some(value)])
                            .with_precision_and_scale(3, 2)
                            .unwrap(),
                    ),
                ],
            )
            .unwrap()
        };
        let expected = "AgwCAEA9dDhAPafQ";

        let mut global = HashAggregate::new(
            Box::new(Input::new(
                RecordBatch::try_new(
                    Arc::clone(&schema),
                    vec![
                        Arc::new(Int64Array::from(vec![1, 1])),
                        Arc::new(
                            arrow::array::Decimal128Array::from(vec![Some(120), Some(230)])
                                .with_precision_and_scale(3, 2)
                                .unwrap(),
                        ),
                    ],
                )
                .unwrap(),
            )),
            vec![],
            vec![AggExpr::new(AggFunc::ApproxSet, "v")],
        )
        .unwrap();
        let global_result = global.next_batch().unwrap().unwrap();
        assert_eq!(
            global_result.column(0).as_string::<i32>().value(0),
            expected
        );

        let partials = [batch(120), batch(230)]
            .into_iter()
            .map(|batch| {
                let states = HashAggregate::new(
                    Box::new(Input::new(batch)),
                    vec!["g".into()],
                    vec![AggExpr::new(AggFunc::ApproxSet, "v")],
                )
                .unwrap()
                .into_grouped_states()
                .unwrap();
                grouped_aggregate_states_to_schema_batch(
                    &states,
                    &[DataType::Int64],
                    &[DataType::Utf8],
                )
                .unwrap()
            })
            .collect::<Vec<_>>();
        let decoded = grouped_aggregate_states_from_batches(&partials).unwrap();
        let merged = merge_grouped_aggregate_states(decoded).unwrap();
        let finalized = finalize_grouped_aggregate_states(&merged).unwrap();
        assert_eq!(finalized.len(), 1);
        assert_eq!(
            finalized[0].values,
            vec![FinalAggregateValue::Utf8(Some(expected.into()))]
        );
    }

    /// `APPROX_COUNT_DISTINCT_STATE` answers the sketch `APPROX_COUNT_DISTINCT`
    /// estimates from, byte for byte; `COLUMN_STATISTICS` answers the
    /// profile the storage read computes — both as text, on the global
    /// path (arrays) and the grouped path (a row at a time), and the
    /// profile of a group with only nulls counts them.
    #[test]
    fn state_returning_aggregates_answer_the_sketches_as_text() {
        use kaveon_storage::ColumnReadProfile;
        let schema = Arc::new(Schema::new(vec![
            Field::new("g", DataType::Int64, false),
            Field::new("v", DataType::Int64, true),
            Field::new("t", DataType::Utf8, true),
        ]));
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(Int64Array::from(vec![1, 1, 2, 2, 2])),
                Arc::new(Int64Array::from(vec![Some(10), Some(-4), None, None, None])),
                Arc::new(StringArray::from(vec![
                    Some("b"),
                    Some("a"),
                    Some("c"),
                    None,
                    Some("c"),
                ])),
            ],
        )
        .unwrap();
        let expressions = vec![
            AggExpr::new(AggFunc::ApproxDistinctState, "t"),
            AggExpr::new(AggFunc::ColumnStatistics, "v"),
            AggExpr::new(AggFunc::ColumnStatistics, "t"),
            AggExpr::new(AggFunc::ApproxDistinct, "t"),
        ];
        assert_eq!(
            aggregate_output_types(&expressions, &schema).unwrap(),
            vec![
                DataType::Utf8,
                DataType::Utf8,
                DataType::Utf8,
                DataType::Int64
            ]
        );
        let expected = |rows: &[usize]| {
            let mut sketch = HllSketch::default_precision();
            let mut v = ColumnReadProfile::new(&DataType::Int64).unwrap();
            let mut t = ColumnReadProfile::new(&DataType::Utf8).unwrap();
            for row in rows {
                let slice = batch.slice(*row, 1);
                if !slice.column(2).is_null(0) {
                    sketch.insert_text(slice.column(2).as_string::<i32>().value(0));
                }
                v.fold_array(slice.column(1)).unwrap();
                t.fold_array(slice.column(2)).unwrap();
            }
            (
                kaveon_core::sketch::base64_encode(&sketch.to_bytes()),
                String::from_utf8(v.to_json_bytes().unwrap()).unwrap(),
                String::from_utf8(t.to_json_bytes().unwrap()).unwrap(),
                sketch.estimate(),
            )
        };
        let check = |result: &RecordBatch, row: usize, rows: &[usize]| {
            let (sketch, v, t, estimate) = expected(rows);
            assert_eq!(result.column(0).as_string::<i32>().value(row), sketch);
            assert_eq!(result.column(1).as_string::<i32>().value(row), v);
            assert_eq!(result.column(2).as_string::<i32>().value(row), t);
            assert_eq!(
                result.column(3).as_primitive::<Int64Type>().value(row),
                i64::try_from(estimate).unwrap()
            );
            let profile = ColumnReadProfile::from_json_bytes(v.as_bytes()).unwrap();
            assert_eq!(
                profile.nulls,
                rows.iter().filter(|r| **r >= 2).count() as u64
            );
            assert!(profile.quantiles.is_some());
            assert_eq!(
                profile.quantiles.as_ref().unwrap().count(),
                rows.len() as u64 - profile.nulls
            );
        };
        let mut global = HashAggregate::new(
            Box::new(Input::new(batch.clone())),
            vec![],
            expressions.clone(),
        )
        .unwrap();
        let result = global.next_batch().unwrap().unwrap();
        check(&result, 0, &[0, 1, 2, 3, 4]);
        let mut grouped = HashAggregate::new(
            Box::new(Input::new(batch.clone())),
            vec!["g".into()],
            expressions,
        )
        .unwrap();
        let result = grouped.next_batch().unwrap().unwrap();
        assert_eq!(result.num_rows(), 2);
        let keys = result.column(0).as_primitive::<Int64Type>();
        for row in 0..2 {
            let group = keys.value(row);
            check(
                &result.slice(0, 2).project(&[1, 2, 3, 4]).unwrap(),
                row,
                if group == 1 { &[0, 1] } else { &[2, 3, 4] },
            );
        }
    }

    #[test]
    fn approximate_aggregates_refuse_what_a_sketch_cannot_fold() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("d", DataType::Date32, true),
            Field::new("t", DataType::Utf8, true),
            Field::new("n", DataType::Int64, true),
        ]));
        let batch = RecordBatch::new_empty(schema);
        let refused = |expression: AggExpr| {
            HashAggregate::new(
                Box::new(Input::new(batch.clone())),
                vec![],
                vec![expression],
            )
            .err()
            .map(|error| error.to_string())
            .unwrap_or_default()
        };
        assert!(refused(AggExpr::new(AggFunc::ApproxDistinct, "*")).contains("column argument"));
        assert!(
            refused(AggExpr::approx_percentile(
                "t",
                Percentiles {
                    fractions: vec![0.5],
                    list: false
                }
            ))
            .contains("numeric column")
        );
        assert!(
            refused(AggExpr::approx_percentile(
                "d",
                Percentiles {
                    fractions: vec![0.5],
                    list: false
                }
            ))
            .contains("numeric column")
        );
        assert!(refused(AggExpr::new(AggFunc::ApproxPercentile, "n")).contains("percentiles"));
        assert!(
            HashAggregate::new(
                Box::new(Input::new(batch.clone())),
                vec![],
                vec![AggExpr::new(AggFunc::ApproxDistinct, "d")]
            )
            .is_ok()
        );
    }
}
