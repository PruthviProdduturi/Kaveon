use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::parser::parse_sql;
use kaveon_core::predicate::ScalarValue;
use kaveon_core::{
    ApproxMostFrequentConfig, BinaryOp, CastTarget, DateField, Expr, KaveonError, Percentiles,
    Result, WindowFrame, WindowFrameBound, WindowFrameUnits, expression_contains_column,
    is_aggregate_function,
};
use sqlparser::ast;
use sqlparser::ast::visit_expressions_mut;
use std::ops::ControlFlow;

thread_local! {
    static PLANNING_NOW_MICROS: Cell<Option<i64>> = const { Cell::new(None) };
}

struct PlanningClockGuard(Option<i64>);

impl PlanningClockGuard {
    fn enter() -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros()
            .min(i64::MAX as u128) as i64;
        Self(PLANNING_NOW_MICROS.with(|clock| clock.replace(Some(now))))
    }
}

impl Drop for PlanningClockGuard {
    fn drop(&mut self) {
        PLANNING_NOW_MICROS.with(|clock| clock.set(self.0.take()));
    }
}

fn planning_now_micros() -> i64 {
    PLANNING_NOW_MICROS.with(|clock| {
        clock.get().unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_micros()
                .min(i64::MAX as u128) as i64
        })
    })
}

/// A top-level ordering key: expression, direction, and null placement.
/// Window specifications keep their existing `(Expr, bool)` representation.
pub type OrderKey = (Expr, bool, bool);

#[derive(Debug, Clone, PartialEq)]
pub enum AggregateExpr {
    Count {
        expr: Expr,
        distinct: bool,
    },
    Sum {
        expr: Expr,
        distinct: bool,
    },
    Avg {
        expr: Expr,
        distinct: bool,
    },
    /// Numerically stable population/sample standard deviation and variance.
    StddevPop {
        expr: Expr,
        distinct: bool,
    },
    StddevSamp {
        expr: Expr,
        distinct: bool,
    },
    VariancePop {
        expr: Expr,
        distinct: bool,
    },
    VarianceSamp {
        expr: Expr,
        distinct: bool,
    },
    /// `STRING_AGG([DISTINCT] expr, literal_separator)`, optionally ordered by
    /// the same value expression through SQL Server's `WITHIN GROUP` clause.
    StringAgg {
        expr: Expr,
        delimiter: Expr,
        distinct: bool,
        /// `Some(true)` means descending, `Some(false)` ascending.  The
        /// bounded contract intentionally permits only the aggregate value as
        /// the order key so distributed merges can retain exact semantics.
        order_desc: Option<bool>,
    },
    /// ARRAY_AGG over supported scalar values. Ordered forms retain every SQL
    /// order key so execution can preserve typed ordering and tie-breaks.
    ArrayAgg {
        expr: Expr,
        distinct: bool,
        order_by: Vec<OrderKey>,
        /// SQL FILTER predicate. ARRAY_AGG retains included NULL values, so
        /// the predicate cannot be lowered to a CASE on the value argument.
        filter: Option<Expr>,
        /// Internal column name for distinct ARRAY_AGG calls with identical
        /// value arguments.
        output_alias: Option<String>,
    },
    Min(Expr),
    Max(Expr),
    BitwiseAnd(Expr),
    BitwiseOr(Expr),
    BitwiseXor(Expr),
    Histogram(Expr),
    MapAgg(Expr),
    MapUnion(Expr),
    MultimapAgg(Expr),
    MinBy(Expr),
    MaxBy(Expr),
    Corr(Expr),
    CovarPop(Expr),
    CovarSamp(Expr),
    GeometricMean(Expr),
    Skewness(Expr),
    Kurtosis(Expr),
    RegrSlope(Expr),
    RegrIntercept(Expr),
    BoolAnd(Expr),
    BoolOr(Expr),
    Every(Expr),
    /// `APPROX_COUNT_DISTINCT(expr)` (`APPROX_DISTINCT` in Trino's name):
    /// the distinct count from a HyperLogLog sketch. `as_count` marks a
    /// `COUNT(DISTINCT expr)` the `approximate` session setting turned
    /// into a sketch: the output keeps COUNT's name, so the projection
    /// written over it still binds.
    ApproxDistinct {
        expr: Expr,
        as_count: bool,
        max_error: Option<f64>,
    },
    /// `APPROX_PERCENTILE(expr, p)` or `APPROX_PERCENTILE(expr, weight, p[, accuracy])`
    /// with a scalar or array of fractions:
    /// the values at the fractions from a KLL sketch.
    ApproxPercentile {
        expr: Expr,
        percentiles: Percentiles,
    },
    /// Trino's bounded Space-Saving top-frequency aggregate.
    ApproxMostFrequent {
        expr: Expr,
        config: ApproxMostFrequentConfig,
    },
    /// `APPROX_COUNT_DISTINCT_STATE(expr)`: the HyperLogLog sketch itself,
    /// as base64 text of its compact encoding, mergeable with any other.
    ApproxDistinctState(Expr),
    /// Trino `APPROX_SET(expr)`: an Airlift-compatible HyperLogLog value.
    ApproxSet(Expr),
    MergeHll(Expr),
    /// `COLUMN_STATISTICS(expr)`: the column's read profile over the rows
    /// aggregated — null count, exact bounds, the distinct-count and
    /// quantile sketches — as the JSON `ANALYZE` stores per column.
    ColumnStatistics(Expr),
}

impl AggregateExpr {
    /// The function's canonical upper-case name.
    pub fn function_name(&self) -> &'static str {
        match self {
            Self::Count { .. } => "COUNT",
            Self::Sum { .. } => "SUM",
            Self::Avg { .. } => "AVG",
            Self::StddevPop { .. } => "STDDEV_POP",
            Self::StddevSamp { .. } => "STDDEV_SAMP",
            Self::VariancePop { .. } => "VAR_POP",
            Self::VarianceSamp { .. } => "VAR_SAMP",
            Self::StringAgg { .. } => "STRING_AGG",
            Self::ArrayAgg { .. } => "ARRAY_AGG",
            Self::Min(_) => "MIN",
            Self::Max(_) => "MAX",
            Self::BitwiseAnd(_) => "BITWISE_AND_AGG",
            Self::BitwiseOr(_) => "BITWISE_OR_AGG",
            Self::BitwiseXor(_) => "BITWISE_XOR_AGG",
            Self::Histogram(_) => "HISTOGRAM",
            Self::MapAgg(_) => "MAP_AGG",
            Self::MapUnion(_) => "MAP_UNION",
            Self::MultimapAgg(_) => "MULTIMAP_AGG",
            Self::MinBy(_) => "MIN_BY",
            Self::MaxBy(_) => "MAX_BY",
            Self::Corr(_) => "CORR",
            Self::CovarPop(_) => "COVAR_POP",
            Self::CovarSamp(_) => "COVAR_SAMP",
            Self::GeometricMean(_) => "GEOMETRIC_MEAN",
            Self::Skewness(_) => "SKEWNESS",
            Self::Kurtosis(_) => "KURTOSIS",
            Self::RegrSlope(_) => "REGR_SLOPE",
            Self::RegrIntercept(_) => "REGR_INTERCEPT",
            Self::BoolAnd(_) => "BOOL_AND",
            Self::BoolOr(_) => "BOOL_OR",
            Self::Every(_) => "EVERY",
            Self::ApproxDistinct { .. } => "APPROX_COUNT_DISTINCT",
            Self::ApproxPercentile { .. } => "APPROX_PERCENTILE",
            Self::ApproxMostFrequent { .. } => "APPROX_MOST_FREQUENT",
            Self::ApproxDistinctState(_) => "APPROX_COUNT_DISTINCT_STATE",
            Self::ApproxSet(_) => "APPROX_SET",
            Self::MergeHll(_) => "MERGE",
            Self::ColumnStatistics(_) => "COLUMN_STATISTICS",
        }
    }

    /// The expression the aggregate is over (`*` for `COUNT(*)`).
    pub fn argument(&self) -> &Expr {
        match self {
            Self::Count { expr, .. }
            | Self::Sum { expr, .. }
            | Self::Avg { expr, .. }
            | Self::StddevPop { expr, .. }
            | Self::StddevSamp { expr, .. }
            | Self::VariancePop { expr, .. }
            | Self::VarianceSamp { expr, .. }
            | Self::StringAgg { expr, .. }
            | Self::ArrayAgg { expr, .. }
            | Self::Min(expr)
            | Self::Max(expr)
            | Self::BitwiseAnd(expr)
            | Self::BitwiseOr(expr)
            | Self::BitwiseXor(expr)
            | Self::Histogram(expr)
            | Self::MapAgg(expr)
            | Self::MapUnion(expr)
            | Self::MultimapAgg(expr)
            | Self::MinBy(expr)
            | Self::MaxBy(expr)
            | Self::Corr(expr)
            | Self::CovarPop(expr)
            | Self::CovarSamp(expr)
            | Self::GeometricMean(expr)
            | Self::Skewness(expr)
            | Self::Kurtosis(expr)
            | Self::RegrSlope(expr)
            | Self::RegrIntercept(expr)
            | Self::BoolAnd(expr)
            | Self::BoolOr(expr)
            | Self::Every(expr)
            | Self::ApproxDistinct { expr, .. }
            | Self::ApproxPercentile { expr, .. }
            | Self::ApproxMostFrequent { expr, .. }
            | Self::ApproxDistinctState(expr)
            | Self::ApproxSet(expr)
            | Self::MergeHll(expr)
            | Self::ColumnStatistics(expr) => expr,
        }
    }

    pub fn argument_mut(&mut self) -> &mut Expr {
        match self {
            Self::Count { expr, .. }
            | Self::Sum { expr, .. }
            | Self::Avg { expr, .. }
            | Self::StddevPop { expr, .. }
            | Self::StddevSamp { expr, .. }
            | Self::VariancePop { expr, .. }
            | Self::VarianceSamp { expr, .. }
            | Self::StringAgg { expr, .. }
            | Self::ArrayAgg { expr, .. }
            | Self::Min(expr)
            | Self::Max(expr)
            | Self::BitwiseAnd(expr)
            | Self::BitwiseOr(expr)
            | Self::BitwiseXor(expr)
            | Self::Histogram(expr)
            | Self::MapAgg(expr)
            | Self::MapUnion(expr)
            | Self::MultimapAgg(expr)
            | Self::MinBy(expr)
            | Self::MaxBy(expr)
            | Self::Corr(expr)
            | Self::CovarPop(expr)
            | Self::CovarSamp(expr)
            | Self::GeometricMean(expr)
            | Self::Skewness(expr)
            | Self::Kurtosis(expr)
            | Self::RegrSlope(expr)
            | Self::RegrIntercept(expr)
            | Self::BoolAnd(expr)
            | Self::BoolOr(expr)
            | Self::Every(expr)
            | Self::ApproxDistinct { expr, .. }
            | Self::ApproxPercentile { expr, .. }
            | Self::ApproxMostFrequent { expr, .. }
            | Self::ApproxDistinctState(expr)
            | Self::ApproxSet(expr)
            | Self::MergeHll(expr)
            | Self::ColumnStatistics(expr) => expr,
        }
    }

    /// The function name the statement wrote: `COUNT` for a distinct
    /// count the `approximate` setting answers from a sketch.
    pub fn written_name(&self) -> &'static str {
        match self {
            Self::ApproxDistinct { as_count: true, .. } => "COUNT",
            other => other.function_name(),
        }
    }

    /// The call's arguments as written: the expression, then for
    /// `APPROX_PERCENTILE` the fraction (or `ARRAY[…]` of fractions) as
    /// literals — what a projection's `Expr::Function` over the aggregate
    /// carries, so both name the output alike.
    pub fn arguments(&self) -> Vec<Expr> {
        let mut args = vec![self.argument().clone()];
        if let Self::ApproxDistinct {
            max_error: Some(error),
            ..
        } = self
        {
            args.push(Expr::Literal(ScalarValue::Float64(*error)));
        } else if let Self::StringAgg { delimiter, .. } = self {
            args.push(delimiter.clone());
        } else if let Self::ApproxPercentile { percentiles, .. } = self {
            let literals = percentiles
                .fractions
                .iter()
                .map(|fraction| Expr::Literal(ScalarValue::Float64(*fraction)))
                .collect::<Vec<_>>();
            args.push(if percentiles.list {
                Expr::Function {
                    name: "ARRAY".into(),
                    args: literals,
                }
            } else {
                literals.into_iter().next().expect("validated non-empty")
            });
        } else if let Self::ApproxMostFrequent { config, .. } = self {
            args.insert(
                0,
                Expr::Cast {
                    expr: Box::new(Expr::Literal(ScalarValue::Int64(i64::from(config.buckets)))),
                    data_type: CastTarget::Int32,
                },
            );
            args.push(Expr::Cast {
                expr: Box::new(Expr::Literal(ScalarValue::Int64(i64::from(
                    config.capacity,
                )))),
                data_type: CastTarget::Int32,
            });
        }
        args
    }

    /// Any additional source expressions required by the aggregate operator.
    pub fn ordering_expressions(&self) -> Vec<&Expr> {
        match self {
            Self::ArrayAgg { order_by, .. } => order_by.iter().map(|(expr, _, _)| expr).collect(),
            _ => Vec::new(),
        }
    }

    /// The call as an expression, as a projection writes it.
    pub fn as_function(&self) -> Expr {
        if let Self::ArrayAgg {
            expr,
            distinct,
            filter: Some(filter),
            order_by,
            ..
        } = self
        {
            let mut args = vec![
                expr.clone(),
                filter.clone(),
                Expr::Literal(ScalarValue::Bool(*distinct)),
            ];
            args.extend(
                order_by
                    .iter()
                    .map(|(key, ascending, nulls_first)| Expr::Function {
                        name: "__KAVEON_ARRAY_AGG_ORDER_KEY".into(),
                        args: vec![
                            key.clone(),
                            Expr::Literal(ScalarValue::Bool(*ascending)),
                            Expr::Literal(ScalarValue::Bool(*nulls_first)),
                        ],
                    }),
            );
            return Expr::Function {
                name: "__KAVEON_FILTERED_ARRAY_AGG".into(),
                args,
            };
        }
        Expr::Function {
            name: self.written_name().into(),
            args: self.arguments(),
        }
    }

    /// The output column the planners name this aggregate by when the
    /// statement gives no alias.
    pub fn output_name(&self) -> String {
        if let Self::ArrayAgg {
            output_alias: Some(name),
            ..
        } = self
        {
            return name.clone();
        }
        kaveon_core::aggregate_output_name(self.written_name(), &self.arguments())
    }

    /// Whether the result is an estimate from a sketch.
    pub fn is_approximate(&self) -> bool {
        matches!(
            self,
            Self::ApproxDistinct { .. }
                | Self::ApproxPercentile { .. }
                | Self::ApproxMostFrequent { .. }
        )
    }

    /// `COUNT(DISTINCT expr)` as `APPROX_COUNT_DISTINCT(expr)`: what the
    /// `approximate` session setting asks for. Every other aggregate is
    /// unchanged.
    pub fn approximated(self) -> Self {
        match self {
            Self::Count {
                expr,
                distinct: true,
            } => Self::ApproxDistinct {
                expr,
                as_count: true,
                max_error: None,
            },
            other => other,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinType {
    Inner,
    Left,
    Right,
    Full,
    Cross,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinDistribution {
    Partitioned,
    BroadcastRight,
}

#[derive(Debug, Clone)]
pub enum LogicalPlan {
    Scan {
        table: String,
        alias: Option<String>,
        columns: Option<Vec<String>>,
    },
    /// Array expressions expanded into rows by `UNNEST` in `FROM`. Constant
    /// relations use a zero-input fragment; a correlated expression is kept
    /// on the right side of a cross join so the physical planner can route it
    /// through the input-aware lateral operator.
    Unnest {
        expressions: Vec<Expr>,
        columns: Vec<String>,
        with_ordinality: bool,
        ordinality_column: String,
        ordinality_start: i64,
    },
    Join {
        left: Box<LogicalPlan>,
        right: Box<LogicalPlan>,
        join_type: JoinType,
        condition: Option<Expr>,
        /// The right side is a scalar subquery: each left row may match at
        /// most one right row or execution fails with SUBQUERY_MULTIPLE_ROWS.
        assert_single_match: bool,
        /// Column names from `JOIN ... USING`; used by binding to suppress
        /// the duplicate right-hand output columns for wildcard projections.
        using_columns: Option<Vec<String>>,
        distribution: JoinDistribution,
    },
    Filter {
        input: Box<LogicalPlan>,
        predicate: Expr,
    },
    Project {
        input: Box<LogicalPlan>,
        columns: Vec<Expr>,
    },
    Aggregate {
        input: Box<LogicalPlan>,
        group_by: Vec<Expr>,
        aggregates: Vec<AggregateExpr>,
    },
    Sort {
        input: Box<LogicalPlan>,
        order_by: Vec<OrderKey>,
    },
    Limit {
        input: Box<LogicalPlan>,
        count: usize,
    },
    Offset {
        input: Box<LogicalPlan>,
        count: usize,
    },
    Distinct {
        input: Box<LogicalPlan>,
    },
    Union {
        inputs: Vec<LogicalPlan>,
        all: bool,
    },
    Window {
        input: Box<LogicalPlan>,
        window_exprs: Vec<Expr>,
    },
    Intersect {
        left: Box<LogicalPlan>,
        right: Box<LogicalPlan>,
        all: bool,
    },
    Except {
        left: Box<LogicalPlan>,
        right: Box<LogicalPlan>,
        all: bool,
    },
    /// Rows of `left` with a match in `right` on the key. `residual`, when
    /// present, is evaluated over each (left row, right row) pair sharing
    /// a key, and a left row matches when any pair holds: the shape a
    /// correlated `EXISTS` takes when its WHERE carries more than the
    /// equality (`l2.l_orderkey = l1.l_orderkey AND l2.l_suppkey <>
    /// l1.l_suppkey`). Only the binder sets it.
    SemiJoin {
        left: Box<LogicalPlan>,
        right: Box<LogicalPlan>,
        left_key: Expr,
        right_key: Expr,
        residual: Option<Expr>,
    },
    /// Rows of `left` without a match in `right`; `residual` as for
    /// `SemiJoin` (a left row is kept when no pair holds).
    AntiJoin {
        left: Box<LogicalPlan>,
        right: Box<LogicalPlan>,
        left_key: Expr,
        right_key: Expr,
        residual: Option<Expr>,
        /// `NOT IN` requires the complete right relation to observe a NULL
        /// key on any worker. `NOT EXISTS` remains an ordinary anti join.
        null_aware: bool,
    },
}

/// A sort whose output is cut to a window: the sorted input, its keys, the
/// rows to skip and the rows to keep.
#[derive(Debug, Clone, Copy)]
pub struct TopNShape<'a> {
    pub input: &'a LogicalPlan,
    pub order_by: &'a [OrderKey],
    pub skip: usize,
    pub fetch: usize,
}

impl TopNShape<'_> {
    /// The rows a top-N must retain to serve the window: the skipped rows
    /// and the fetched ones.
    pub fn retained(&self) -> usize {
        self.skip.saturating_add(self.fetch)
    }
}

impl LogicalPlan {
    /// The aggregates the plan computes, top down.
    pub fn aggregates(&self) -> Vec<&AggregateExpr> {
        let mut out = Vec::new();
        if let LogicalPlan::Aggregate { aggregates, .. } = self {
            out.extend(aggregates.iter());
        }
        for input in self.inputs() {
            out.extend(input.aggregates());
        }
        out
    }

    /// The plan's direct inputs.
    pub fn inputs(&self) -> Vec<&LogicalPlan> {
        match self {
            LogicalPlan::Scan { .. } | LogicalPlan::Unnest { .. } => Vec::new(),
            LogicalPlan::Filter { input, .. }
            | LogicalPlan::Project { input, .. }
            | LogicalPlan::Aggregate { input, .. }
            | LogicalPlan::Sort { input, .. }
            | LogicalPlan::Limit { input, .. }
            | LogicalPlan::Offset { input, .. }
            | LogicalPlan::Distinct { input }
            | LogicalPlan::Window { input, .. } => vec![input.as_ref()],
            LogicalPlan::Join { left, right, .. }
            | LogicalPlan::Intersect { left, right, .. }
            | LogicalPlan::Except { left, right, .. }
            | LogicalPlan::SemiJoin { left, right, .. }
            | LogicalPlan::AntiJoin { left, right, .. } => vec![left.as_ref(), right.as_ref()],
            LogicalPlan::Union { inputs, .. } => inputs.iter().collect(),
        }
    }

    pub fn inputs_mut(&mut self) -> Vec<&mut LogicalPlan> {
        match self {
            LogicalPlan::Scan { .. } | LogicalPlan::Unnest { .. } => Vec::new(),
            LogicalPlan::Filter { input, .. }
            | LogicalPlan::Project { input, .. }
            | LogicalPlan::Aggregate { input, .. }
            | LogicalPlan::Sort { input, .. }
            | LogicalPlan::Limit { input, .. }
            | LogicalPlan::Offset { input, .. }
            | LogicalPlan::Distinct { input }
            | LogicalPlan::Window { input, .. } => vec![input.as_mut()],
            LogicalPlan::Join { left, right, .. }
            | LogicalPlan::Intersect { left, right, .. }
            | LogicalPlan::Except { left, right, .. }
            | LogicalPlan::SemiJoin { left, right, .. }
            | LogicalPlan::AntiJoin { left, right, .. } => vec![left.as_mut(), right.as_mut()],
            LogicalPlan::Union { inputs, .. } => inputs.iter_mut().collect(),
        }
    }

    /// `LIMIT n` straight over a sort, with or without an `OFFSET` between
    /// them: the shape a top-N serves without ever holding the whole
    /// sorted input. `ORDER BY … OFFSET 1000 LIMIT 10` keeps 1010 rows,
    /// not the eighteen million it sorts.
    pub fn top_n(&self) -> Option<TopNShape<'_>> {
        let LogicalPlan::Limit { input, count } = self else {
            return None;
        };
        let (input, skip) = match input.as_ref() {
            LogicalPlan::Offset { input, count } => (input.as_ref(), *count),
            other => (other, 0),
        };
        let LogicalPlan::Sort { input, order_by } = input else {
            return None;
        };
        Some(TopNShape {
            input,
            order_by,
            skip,
            fetch: *count,
        })
    }
}

/// Lower `sql` to a plan that runs as lowered. A subquery may reference
/// only its own relations: an executor that resolves columns by name would
/// read `l1.l_orderkey` inside a subquery over `l2` as `l2`'s own
/// `l_orderkey` and answer wrongly, so a reference to the enclosing query
/// is refused here. The embedded CLI planner takes this path.
pub fn sql_to_logical_plan(sql: &str) -> Result<LogicalPlan> {
    lower(sql, false, false)
}

/// Lower `sql` for the binder (`kaveon_optim::binder::bind`), which runs
/// before the plan does: a subquery may reference the enclosing query, and
/// the binder turns each such reference into a key or a residual of the
/// join that brings the subquery in, or refuses it by name. Both API
/// pipelines take this path; a plan lowered this way must not run unbound.
pub fn sql_to_logical_plan_for_binder(sql: &str) -> Result<LogicalPlan> {
    lower(sql, true, false)
}

/// Lower a statement after binding typed positional values to `$1`, `$2`, …
/// placeholders in the parsed AST. Values are replaced as AST literals, never
/// interpolated into SQL text.
pub fn sql_to_logical_plan_for_binder_with_parameters(
    sql: &str,
    parameters: &[ScalarValue],
) -> Result<LogicalPlan> {
    let parameters = parameters
        .iter()
        .cloned()
        .map(ParameterValue::Scalar)
        .collect::<Vec<_>>();
    sql_to_logical_plan_for_binder_with_parameter_values(sql, &parameters, &HashMap::new())
}

/// A parameter value accepted by the statement binder. Arrays are lowered to
/// the same typed `ARRAY[...]` expression used by SQL literals; nested arrays
/// remain representable without adding container variants to execution
/// `ScalarValue`.
#[derive(Debug, Clone, PartialEq)]
pub enum ParameterValue {
    Scalar(ScalarValue),
    Array(Vec<ParameterValue>),
    /// A map parameter is lowered to the same typed `MAP(keys, values)`
    /// expression used by ordinary SQL. Keys are kept as parameters too so
    /// nested arrays/maps retain their type and null semantics until the
    /// normal expression lowerer validates them.
    Map(Vec<(ParameterValue, ParameterValue)>),
}

/// Lower SQL after binding both positional (`$1`, `?`) and named (`:name`)
/// values to typed AST literals. Binding happens before planning so values are
/// never interpolated into SQL text or sent as an untyped worker parameter.
pub fn sql_to_logical_plan_for_binder_with_parameter_bindings(
    sql: &str,
    parameters: &[ScalarValue],
    named_parameters: &HashMap<String, ScalarValue>,
) -> Result<LogicalPlan> {
    let parameters = parameters
        .iter()
        .cloned()
        .map(ParameterValue::Scalar)
        .collect::<Vec<_>>();
    let named_parameters = named_parameters
        .iter()
        .map(|(name, value)| (name.clone(), ParameterValue::Scalar(value.clone())))
        .collect::<HashMap<_, _>>();
    sql_to_logical_plan_for_binder_with_parameter_values(sql, &parameters, &named_parameters)
}

/// Lower SQL after binding scalar or array parameter values to typed AST
/// literals. Array parameters are recursively converted to `ARRAY[...]`.
pub fn sql_to_logical_plan_for_binder_with_parameter_values(
    sql: &str,
    parameters: &[ParameterValue],
    named_parameters: &HashMap<String, ParameterValue>,
) -> Result<LogicalPlan> {
    let mut statements = parse_sql(sql)?;
    bind_parameters(&mut statements, parameters, named_parameters)?;
    lower_statements(statements, true, false)
}

/// Lower Trino protocol SQL with its integer literal widths before binding it
/// to the same relational operators and worker expressions as native SQL.
pub fn trino_logical_plan(
    sql: &str,
    parameters: &[ParameterValue],
    named_parameters: &HashMap<String, ParameterValue>,
    approximate: bool,
) -> Result<LogicalPlan> {
    trino_logical_plan_with_session_timezone(sql, parameters, named_parameters, approximate, "UTC")
}

/// Trino protocol planning with the request's session zone embedded into
/// AT TIME ZONE expressions. Trino first interprets an unzoned timestamp in
/// the session zone, then renders that instant in the requested zone.
pub fn trino_logical_plan_with_session_timezone(
    sql: &str,
    parameters: &[ParameterValue],
    named_parameters: &HashMap<String, ParameterValue>,
    approximate: bool,
    session_timezone: &str,
) -> Result<LogicalPlan> {
    let mut statements = parse_sql(sql)?;
    bind_parameters(&mut statements, parameters, named_parameters)?;
    crate::trino_arithmetic::bind(&mut statements);
    let session_timezone = session_timezone.trim();
    if session_timezone.is_empty() {
        return Err(sql_err("Trino session time zone must not be empty"));
    }
    let validation = visit_expressions_mut(&mut statements, &mut |expression: &mut ast::Expr| {
        if let ast::Expr::TypedString {
            data_type: ast::DataType::Time(_, _),
            value,
        } = expression
            && let Err(error) = normalize_protocol_time(value)
        {
            return ControlFlow::Break(error);
        }
        if let ast::Expr::Function(func) = expression {
            let prefix = match func.name.to_string().to_ascii_uppercase().as_str() {
                // This dialect always returns an array, including for string inputs.
                "REPEAT" => {
                    func.name = ast::ObjectName(vec![ast::Ident::new("__KAVEON_REPEAT_VALUE")]);
                    None
                }
                "TIMEZONE" => Some("__KAVEON_SESSION_TIMEZONE_"),
                "CURRENT_TIMEZONE" => Some("__KAVEON_CURRENT_ZONE_"),
                "FROM_UNIXTIME" => Some("__KAVEON_EPOCH_MS_"),
                "FROM_UNIXTIME_NANOS" => Some("__KAVEON_EPOCH_NS_"),
                "FROM_ISO8601_TIMESTAMP" => Some("__KAVEON_ISO_MS_"),
                "FROM_ISO8601_TIMESTAMP_NANOS" => Some("__KAVEON_ISO_NS_"),
                "PARSE_DATETIME" => Some("__KAVEON_PARSE_DT_"),
                _ => None,
            };
            if let Some(prefix) = prefix {
                func.name =
                    ast::ObjectName(vec![ast::Ident::new(format!("{prefix}{session_timezone}"))]);
            }
        }
        if let ast::Expr::AtTimeZone { time_zone, .. } = expression
            && let ast::Expr::Value(
                ast::Value::SingleQuotedString(target) | ast::Value::DoubleQuotedString(target),
            ) = time_zone.as_ref()
        {
            **time_zone = ast::Expr::Value(ast::Value::SingleQuotedString(format!(
                "__KAVEON_TZ_SESSION__{session_timezone}__TARGET__{target}"
            )));
        }
        ControlFlow::Continue(())
    });
    if let ControlFlow::Break(error) = validation {
        return Err(error);
    }
    lower_statements(statements, true, approximate)
}

/// Parameterized form of [`sql_to_logical_plan_for_binder_approximate`].
pub fn sql_to_logical_plan_for_binder_approximate_with_parameters(
    sql: &str,
    parameters: &[ScalarValue],
) -> Result<LogicalPlan> {
    sql_to_logical_plan_for_binder_approximate_with_parameter_bindings(
        sql,
        parameters,
        &HashMap::new(),
    )
}

/// Approximate-count variant of
/// [`sql_to_logical_plan_for_binder_with_parameter_bindings`].
pub fn sql_to_logical_plan_for_binder_approximate_with_parameter_bindings(
    sql: &str,
    parameters: &[ScalarValue],
    named_parameters: &HashMap<String, ScalarValue>,
) -> Result<LogicalPlan> {
    let parameters = parameters
        .iter()
        .cloned()
        .map(ParameterValue::Scalar)
        .collect::<Vec<_>>();
    let named_parameters = named_parameters
        .iter()
        .map(|(name, value)| (name.clone(), ParameterValue::Scalar(value.clone())))
        .collect::<HashMap<_, _>>();
    sql_to_logical_plan_for_binder_approximate_with_parameter_values(
        sql,
        &parameters,
        &named_parameters,
    )
}

/// Approximate-count variant of
/// [`sql_to_logical_plan_for_binder_with_parameter_values`].
pub fn sql_to_logical_plan_for_binder_approximate_with_parameter_values(
    sql: &str,
    parameters: &[ParameterValue],
    named_parameters: &HashMap<String, ParameterValue>,
) -> Result<LogicalPlan> {
    let mut statements = parse_sql(sql)?;
    bind_parameters(&mut statements, parameters, named_parameters)?;
    lower_statements(statements, true, true)
}

/// [`sql_to_logical_plan_for_binder`] with every plain `COUNT(DISTINCT
/// expr)` lowered as `APPROX_COUNT_DISTINCT` named as COUNT
/// ([`AggregateExpr::approximated`]): the `approximate` session setting.
/// Decided here, before a lone `COUNT(DISTINCT)` becomes a DISTINCT stage.
pub fn sql_to_logical_plan_for_binder_approximate(sql: &str) -> Result<LogicalPlan> {
    lower(sql, true, true)
}

fn lower(sql: &str, outer_references: bool, approximate: bool) -> Result<LogicalPlan> {
    let stmts = parse_sql(sql)?;
    lower_statements(stmts, outer_references, approximate)
}

fn lower_statements(
    mut stmts: Vec<ast::Statement>,
    outer_references: bool,
    approximate: bool,
) -> Result<LogicalPlan> {
    let _planning_clock = PlanningClockGuard::enter();
    if stmts.is_empty() {
        return Err(sql_err("empty query"));
    }
    if stmts.len() > 1 {
        return Err(sql_err("only single statements are supported"));
    }
    if let ControlFlow::Break(err) =
        visit_expressions_mut(&mut stmts, |expr| {
            match lower_listagg(expr)
                .and_then(|_| lower_checksum(expr))
                .and_then(|_| lower_numeric_histogram(expr))
                .and_then(|_| lower_top_n(expr))
            {
                Ok(()) => ControlFlow::Continue(()),
                Err(err) => ControlFlow::Break(err),
            }
        })
    {
        return Err(err);
    }
    match &stmts[0] {
        ast::Statement::Query(query) => query_to_plan(
            query,
            &Lowering {
                outer_references,
                approximate,
                ..Lowering::default()
            },
        ),
        _ => Err(sql_err("only SELECT queries are supported")),
    }
}

// A signed 64-bit contribution times at most i64::MAX rows fits in
// DECIMAL(38,0). Reuse the exact partial SUM and wrap only at finalization.
fn lower_checksum(expr: &mut ast::Expr) -> Result<()> {
    use ast::{Expr as E, FunctionArg, FunctionArgExpr, FunctionArguments};
    let E::Function(call) = expr else {
        return Ok(());
    };
    if !call.name.to_string().eq_ignore_ascii_case("checksum") {
        return Ok(());
    }
    let FunctionArguments::List(list) = &call.args else {
        return Err(sql_err("expected checksum(value)"));
    };
    if list.args.len() != 1
        || argument_expressions(call).count() != 1
        || !list.clauses.is_empty()
        || list.duplicate_treatment == Some(ast::DuplicateTreatment::Distinct)
        || call.over.is_some()
        || !call.within_group.is_empty()
    {
        return Err(sql_err("expected checksum(value) without DISTINCT or OVER"));
    }
    let unary = |f| {
        FunctionArguments::List(ast::FunctionArgumentList {
            duplicate_treatment: None,
            clauses: vec![],
            args: vec![FunctionArg::Unnamed(FunctionArgExpr::Expr(E::Function(f)))],
        })
    };
    let function = |name: &str| ast::ObjectName(vec![ast::Ident::new(name)]);
    let mut sum = call.clone();
    call.filter = None;
    let mut input = call.clone();
    input.name = function("__KAVEON_CHECKSUM_INPUT");
    sum.name = function("SUM");
    sum.args = unary(input);
    call.name = function("__KAVEON_CHECKSUM_FINISH");
    call.args = unary(sum);
    Ok(())
}

// Keep weights and observations in one mergeable aggregate. Compression
// runs once after the final merge so partitions cannot lose low-weight bins.
fn lower_numeric_histogram(expr: &mut ast::Expr) -> Result<()> {
    use ast::{Expr as E, FunctionArg, FunctionArgExpr, FunctionArguments};
    let E::Function(call) = expr else {
        return Ok(());
    };
    if !call
        .name
        .to_string()
        .eq_ignore_ascii_case("numeric_histogram")
    {
        return Ok(());
    }
    let FunctionArguments::List(list) = &call.args else {
        return Err(sql_err("expected numeric_histogram arguments"));
    };
    let args = argument_expressions(call).cloned().collect::<Vec<_>>();
    if !(2..=3).contains(&args.len())
        || args.len() != list.args.len()
        || call.over.is_some()
        || list.duplicate_treatment == Some(ast::DuplicateTreatment::Distinct)
        || !list.clauses.is_empty()
        || !call.within_group.is_empty()
    {
        return Err(sql_err(
            "expected numeric_histogram(buckets, value [, weight])",
        ));
    }
    fn constant(e: &E) -> bool {
        match e {
            E::Value(ast::Value::Number(v, _)) => v.parse::<i64>().is_ok(),
            E::Value(ast::Value::Null) => true,
            E::UnaryOp {
                op: ast::UnaryOperator::Minus | ast::UnaryOperator::Plus,
                expr,
            }
            | E::Cast {
                expr,
                data_type:
                    ast::DataType::BigInt(_) | ast::DataType::Int(_) | ast::DataType::Integer(_),
                ..
            }
            | E::Nested(expr) => constant(expr),
            _ => false,
        }
    }
    if !constant(&args[0]) {
        return Err(sql_err(
            "numeric_histogram requires a constant bucket count",
        ));
    }
    let arg = |e| FunctionArg::Unnamed(FunctionArgExpr::Expr(e));
    let mut paired = call.clone();
    paired.name = ast::ObjectName(vec![ast::Ident::new("__KAVEON_HISTOGRAM_INPUT")]);
    let weight = args
        .get(2)
        .cloned()
        .unwrap_or_else(|| E::Value(ast::Value::Number("1".into(), false)));
    paired.args = FunctionArguments::List(ast::FunctionArgumentList {
        duplicate_treatment: None,
        clauses: vec![],
        args: vec![arg(args[1].clone()), arg(weight)],
    });
    call.filter = None;
    call.name = ast::ObjectName(vec![ast::Ident::new("__KAVEON_NUMERIC_HISTOGRAM")]);
    call.args = FunctionArguments::List(ast::FunctionArgumentList {
        duplicate_treatment: None,
        clauses: vec![],
        args: vec![arg(args[0].clone()), arg(E::Function(paired))],
    });
    Ok(())
}

/// Reuse the ordered aggregate state so independent keys, FILTER and DISTINCT
/// survive partial aggregation. Apply overflow only after the global merge.
fn lower_listagg(expr: &mut ast::Expr) -> Result<()> {
    use ast::{
        Expr as E, FunctionArg as A, FunctionArgExpr as AE, FunctionArgumentClause as Clause,
        FunctionArguments as Args, ListAggOnOverflow as Overflow, Value as V,
    };
    let E::Function(call) = expr else {
        return Ok(());
    };
    if !call.name.to_string().eq_ignore_ascii_case("listagg") {
        return Ok(());
    }
    let Args::List(list) = &call.args else {
        return Err(sql_err("LISTAGG requires an expression"));
    };
    if call.within_group.is_empty()
        || call.over.is_some()
        || call.null_treatment.is_some()
        || !matches!(call.parameters, Args::None)
    {
        return Err(sql_err(
            "LISTAGG requires WITHIN GROUP ordering and cannot be windowed",
        ));
    }
    let [A::Unnamed(AE::Expr(value)), rest @ ..] = list.args.as_slice() else {
        return Err(sql_err("expected LISTAGG value"));
    };
    let sep = match rest {
        [] => String::new(),
        [A::Unnamed(AE::Expr(E::Value(V::SingleQuotedString(v))))] => v.clone(),
        _ => return Err(sql_err("expected literal LISTAGG separator")),
    };
    let (truncate, filler, count) = match list.clauses.as_slice() {
        [] | [Clause::OnOverflow(Overflow::Error)] => (false, String::new(), false),
        [Clause::OnOverflow(Overflow::Truncate { filler, with_count })] => {
            let filler = match filler.as_deref() {
                None => "...".to_string(),
                Some(E::Value(V::SingleQuotedString(text))) => text.clone(),
                _ => return Err(sql_err("expected literal LISTAGG overflow marker")),
            };
            (true, filler, *with_count)
        }
        _ => return Err(sql_err("invalid LISTAGG clause")),
    };
    if sep.len() > 65536 || filler.len() > 65536 {
        return Err(sql_err("LISTAGG separator or marker exceeds 64 KiB"));
    }
    let arg = |e| A::Unnamed(AE::Expr(e));
    let mut ordered = call.clone();
    ordered.name = ast::ObjectName(vec![ast::Ident::new("ARRAY_AGG")]);
    let mut order = std::mem::take(&mut ordered.within_group);
    for key in &mut order {
        key.nulls_first.get_or_insert(false);
    }
    ordered.args = Args::List(ast::FunctionArgumentList {
        duplicate_treatment: list.duplicate_treatment,
        args: vec![arg(value.clone())],
        clauses: vec![Clause::OrderBy(order)],
    });
    call.within_group.clear();
    call.filter = None;
    call.name = ast::ObjectName(vec![ast::Ident::new("__KAVEON_LISTAGG")]);
    call.args = Args::List(ast::FunctionArgumentList {
        duplicate_treatment: None,
        clauses: vec![],
        args: vec![
            arg(E::Function(ordered)),
            arg(E::Value(V::SingleQuotedString(sep))),
            arg(E::Value(V::Boolean(truncate))),
            arg(E::Value(V::SingleQuotedString(filler))),
            arg(E::Value(V::Boolean(count))),
        ],
    });
    Ok(())
}

// Keep the count outside the aggregate so it applies once after partial
// states merge. MIN_BY/MAX_BY discard null keys but retain null payloads.
fn lower_top_n(expr: &mut ast::Expr) -> Result<()> {
    use ast::{Expr as E, FunctionArg, FunctionArgExpr, FunctionArguments};
    let E::Function(call) = expr else {
        return Ok(());
    };
    let FunctionArguments::List(list) = &call.args else {
        return Ok(());
    };
    let name = call.name.to_string().to_ascii_uppercase();
    let keyed = match name.as_str() {
        "MIN" | "MAX" => false,
        "MIN_BY" | "MAX_BY" => true,
        _ => return Ok(()),
    };
    if list.args.len() == 1 + usize::from(keyed) {
        return Ok(());
    }
    if list.args.len() != 2 + usize::from(keyed)
        || call.over.is_some()
        || !list.clauses.is_empty()
        || !call.within_group.is_empty()
        || (keyed && list.duplicate_treatment == Some(ast::DuplicateTreatment::Distinct))
    {
        return Err(sql_err("unsupported top-N aggregate arguments"));
    }
    let args = argument_expressions(call).cloned().collect::<Vec<_>>();
    if args.len() != list.args.len() {
        return Err(sql_err("expected top-N value expressions"));
    }
    let key = &args[usize::from(keyed)];
    if !matches!(key, E::Identifier(_) | E::CompoundIdentifier(_)) {
        return Err(sql_err("project the top-N sort key as a column first"));
    }
    let count = args.last().unwrap();
    fn literal_count(e: &E) -> bool {
        match e {
            E::Value(ast::Value::Number(s, _)) => s.parse::<i64>().is_ok(),
            E::Value(ast::Value::Null) => true,
            E::UnaryOp {
                op: ast::UnaryOperator::Minus | ast::UnaryOperator::Plus,
                expr,
            }
            | E::Nested(expr)
            | E::Cast {
                data_type:
                    ast::DataType::BigInt(_) | ast::DataType::Integer(_) | ast::DataType::Int(_),
                expr,
                ..
            } => literal_count(expr),
            _ => false,
        }
    }
    if !literal_count(count) {
        return Err(sql_err("top-N count requires a constant integer"));
    }
    let arg = |e| FunctionArg::Unnamed(FunctionArgExpr::Expr(e));
    let mut ordered = call.clone();
    ordered.name = ast::ObjectName(vec![ast::Ident::new("ARRAY_AGG")]);
    ordered.args = FunctionArguments::List(ast::FunctionArgumentList {
        duplicate_treatment: list.duplicate_treatment,
        args: vec![arg(args[0].clone())],
        clauses: vec![ast::FunctionArgumentClause::OrderBy(vec![
            ast::OrderByExpr {
                expr: key.clone(),
                asc: Some(name.starts_with("MIN")),
                nulls_first: Some(false),
                with_fill: None,
            },
        ])],
    });
    let valid = Box::new(E::IsNotNull(Box::new(key.clone())));
    ordered.filter = Some(match call.filter.take() {
        Some(left) => Box::new(E::BinaryOp {
            left,
            op: ast::BinaryOperator::And,
            right: valid,
        }),
        None => valid,
    });
    call.name = ast::ObjectName(vec![ast::Ident::new("__KAVEON_TOP_N")]);
    call.args = FunctionArguments::List(ast::FunctionArgumentList {
        duplicate_treatment: None,
        clauses: vec![],
        args: vec![
            arg(E::Function(ordered)),
            arg(E::Value(ast::Value::Number("1".into(), false))),
            arg(count.clone()),
        ],
    });
    Ok(())
}

fn bind_parameters(
    statements: &mut Vec<ast::Statement>,
    parameters: &[ParameterValue],
    named_parameters: &HashMap<String, ParameterValue>,
) -> Result<()> {
    let mut error = None;
    let mut question_index = 0usize;
    let mut maximum_positional_index = 0usize;
    let mut saw_question_placeholder = false;
    let mut saw_dollar_placeholder = false;
    let mut used_named_parameters = std::collections::HashSet::new();
    let mut bind = |expr: &mut ast::Expr| {
        let ast::Expr::Value(ast::Value::Placeholder(name)) = expr else {
            return ControlFlow::<()>::Continue(());
        };
        let index = if name == "?" {
            if saw_dollar_placeholder {
                error = Some(sql_err(
                    "cannot mix '?' and '$n' parameter placeholders".to_owned(),
                ));
                return ControlFlow::Break(());
            }
            saw_question_placeholder = true;
            question_index += 1;
            question_index
        } else if let Some(index) = name.strip_prefix('$').and_then(|n| n.parse::<usize>().ok()) {
            if saw_question_placeholder {
                error = Some(sql_err(
                    "cannot mix '?' and '$n' parameter placeholders".to_owned(),
                ));
                return ControlFlow::Break(());
            }
            saw_dollar_placeholder = true;
            maximum_positional_index = maximum_positional_index.max(index);
            index
        } else if let Some(key) = name.strip_prefix(':') {
            used_named_parameters.insert(key.to_owned());
            if let Some(value) = named_parameters.get(key) {
                match parameter_to_ast_expr(value) {
                    Ok(value) => *expr = value,
                    Err(error_value) => {
                        error = Some(error_value);
                        return ControlFlow::Break(());
                    }
                }
                return ControlFlow::Continue(());
            }
            if named_parameters.is_empty() {
                error = Some(sql_err(format!(
                    "unsupported parameter placeholder '{name}'; use $1, $2, …, ?, or named_parameters"
                )));
            } else {
                error = Some(sql_err(format!(
                    "parameter {name} is not bound (received {} named values)",
                    named_parameters.len()
                )));
            }
            return ControlFlow::Break(());
        } else {
            error = Some(sql_err(format!(
                "unsupported parameter placeholder '{name}'; use $1, $2, … or ?"
            )));
            return ControlFlow::Break(());
        };
        maximum_positional_index = maximum_positional_index.max(index);
        if index == 0 || index > parameters.len() {
            error = Some(sql_err(format!(
                "parameter {name} is not bound (received {} values)",
                parameters.len()
            )));
            return ControlFlow::Break(());
        }
        match parameter_to_ast_expr(&parameters[index - 1]) {
            Ok(value) => *expr = value,
            Err(error_value) => {
                error = Some(error_value);
                return ControlFlow::Break(());
            }
        }
        ControlFlow::Continue(())
    };
    let _ = visit_expressions_mut(statements, &mut bind);
    if error.is_none() {
        if parameters.len() > maximum_positional_index {
            error = Some(sql_err(format!(
                "received {} positional values but the query binds {}",
                parameters.len(),
                maximum_positional_index
            )));
        } else if named_parameters
            .keys()
            .any(|name| !used_named_parameters.contains(name))
        {
            let unused = named_parameters
                .keys()
                .find(|name| !used_named_parameters.contains(*name))
                .expect("unused named parameter exists");
            error = Some(sql_err(format!(
                "named parameter :{unused} was supplied but is not used by the query"
            )));
        }
    }
    error.map_or(Ok(()), Err)
}

fn parameter_to_ast_expr(value: &ParameterValue) -> Result<ast::Expr> {
    match value {
        ParameterValue::Scalar(value) => Ok(ast::Expr::Value(scalar_to_ast_value(value))),
        ParameterValue::Array(values) => Ok(ast::Expr::Array(ast::Array {
            elem: values
                .iter()
                .map(parameter_to_ast_expr)
                .collect::<Result<Vec<_>>>()?,
            named: false,
        })),
        ParameterValue::Map(entries) => {
            let keys = entries
                .iter()
                .map(|(key, _)| parameter_to_ast_expr(key))
                .collect::<Result<Vec<_>>>()?;
            let values = entries
                .iter()
                .map(|(_, value)| parameter_to_ast_expr(value))
                .collect::<Result<Vec<_>>>()?;
            Ok(ast::Expr::Function(ast::Function {
                name: ast::ObjectName(vec![ast::Ident::new("MAP")]),
                args: ast::FunctionArguments::List(ast::FunctionArgumentList {
                    args: vec![
                        ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(ast::Expr::Array(
                            ast::Array {
                                elem: keys,
                                named: false,
                            },
                        ))),
                        ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(ast::Expr::Array(
                            ast::Array {
                                elem: values,
                                named: false,
                            },
                        ))),
                    ],
                    duplicate_treatment: None,
                    clauses: vec![],
                }),
                filter: None,
                null_treatment: None,
                over: None,
                uses_odbc_syntax: false,
                parameters: ast::FunctionArguments::None,
                within_group: vec![],
            }))
        }
    }
}

fn scalar_to_ast_value(value: &ScalarValue) -> ast::Value {
    match value {
        ScalarValue::Null => ast::Value::Null,
        ScalarValue::Bool(value) => ast::Value::Boolean(*value),
        ScalarValue::Int64(value) => ast::Value::Number(value.to_string(), false),
        ScalarValue::Float64(value) => ast::Value::Number(value.to_string(), false),
        ScalarValue::Utf8(value) => ast::Value::SingleQuotedString(value.clone()),
        ScalarValue::Decimal128 {
            value,
            precision: _,
            scale,
        } => {
            let negative = *value < 0;
            let digits = value.unsigned_abs().to_string();
            let scale = (*scale).max(0) as usize;
            let text = if scale == 0 {
                digits
            } else if digits.len() <= scale {
                format!("0.{}{}", "0".repeat(scale - digits.len()), digits)
            } else {
                let split = digits.len() - scale;
                format!("{}.{}", &digits[..split], &digits[split..])
            };
            ast::Value::Number(if negative { format!("-{text}") } else { text }, true)
        }
        ScalarValue::Decimal256 {
            value,
            precision: _,
            scale,
        } => {
            let negative = value.starts_with('-');
            let digits = value.strip_prefix('-').unwrap_or(value);
            let scale = (*scale).max(0) as usize;
            let text = if scale == 0 {
                digits.to_owned()
            } else if digits.len() <= scale {
                format!("0.{}{}", "0".repeat(scale - digits.len()), digits)
            } else {
                let split = digits.len() - scale;
                format!("{}.{}", &digits[..split], &digits[split..])
            };
            ast::Value::Number(if negative { format!("-{text}") } else { text }, true)
        }
    }
}

/// What a query level lowers against: the CTEs in scope, the
/// statement-wide counter that names scalar subquery columns, and whether
/// a subquery may reference the enclosing query (only when the binder
/// will resolve the reference).
#[derive(Clone)]
struct CteDefinition {
    query: ast::Query,
    columns: Vec<String>,
    /// Stable identity for this definition while nested query levels are
    /// lowered.  Names alone are insufficient because an inner WITH may
    /// legally shadow an outer CTE.
    id: usize,
}

#[derive(Clone, Default)]
struct Lowering {
    ctes: HashMap<String, CteDefinition>,
    scalars: Rc<Cell<usize>>,
    next_cte_id: Rc<Cell<usize>>,
    active_ctes: Rc<RefCell<Vec<usize>>>,
    outer_references: bool,
    /// Plain distinct counts lower as sketches.
    approximate: bool,
}

impl Lowering {
    fn scalar_name(&self) -> String {
        let ordinal = self.scalars.get();
        self.scalars.set(ordinal + 1);
        format!("__kaveon_scalar_{ordinal}")
    }

    /// A subquery's plan may reference the enclosing query only when the
    /// binder will resolve the reference.
    fn check_subquery(&self, plan: &LogicalPlan) -> Result<()> {
        if self.outer_references {
            Ok(())
        } else {
            validate_uncorrelated(plan)
        }
    }
}

fn query_to_plan(query: &ast::Query, parent: &Lowering) -> Result<LogicalPlan> {
    let mut context = parent.clone();
    if let Some(with) = &query.with {
        if with.recursive {
            return Err(sql_err("recursive CTEs are not supported"));
        }
        for cte in &with.cte_tables {
            let cte_name = cte.alias.name.value.to_lowercase();
            let cte_id = context.next_cte_id.get();
            context.next_cte_id.set(cte_id + 1);
            context.ctes.insert(
                cte_name,
                CteDefinition {
                    query: *cte.query.clone(),
                    columns: cte
                        .alias
                        .columns
                        .iter()
                        .map(|column| column.name.value.clone())
                        .collect(),
                    id: cte_id,
                },
            );
        }
    }
    let ctes = &context;

    // A single SELECT hands back the bindings its aggregate lowering made,
    // so an ORDER BY that repeats a lowered expression (`ORDER BY a - a % 60`
    // beside `GROUP BY a - a % 60`) resolves to the same column.
    let (plan, bindings) = match query.body.as_ref() {
        ast::SetExpr::Select(select) => select_to_plan_with_bindings(select, ctes)?,
        body => (set_expr_to_plan(body, ctes)?, Vec::new()),
    };

    let (plan, visible) = match &query.order_by {
        Some(ob) => {
            let expanded = expand_tsql_order_by_all(query, ob)?;
            build_order_by(plan, expanded.as_deref().unwrap_or(&ob.exprs), &bindings)?
        }
        None => (plan, None),
    };
    // T-SQL's `TOP n`, which sqlparser hands back on the Select and which
    // nothing here used to read. It belongs at the same point as LIMIT rather
    // than inside the select: `SELECT TOP 3 ... ORDER BY x` means the first
    // three of the ordered result, so applying it before the sort would take
    // an arbitrary three and then order those.
    let top = select_top(&query.body)?;
    let top_percent = select_top_percent(&query.body)?;
    let top_percent_with_ties = select_top_percent_with_ties(&query.body);
    let top_ties = select_top_with_ties(&query.body)?;
    if (top_percent.is_some() || top_ties.is_some())
        && (query.limit.is_some() || query.fetch.is_some())
    {
        return Err(sql_err(
            "TOP and LIMIT/FETCH cannot both bound one query; use one of them",
        ));
    }
    if top_ties.is_some() && query.order_by.is_none() {
        return Err(sql_err("TOP WITH TIES requires an ORDER BY clause"));
    }
    if top_percent_with_ties && query.order_by.is_none() {
        return Err(sql_err("TOP PERCENT WITH TIES requires an ORDER BY clause"));
    }
    let top_fetch = top_ties.map(|count| ast::Fetch {
        with_ties: true,
        percent: false,
        quantity: Some(count),
    });
    let fetch = query.fetch.as_ref().or(top_fetch.as_ref());
    let limit = match (top, &query.limit) {
        (Some(_), Some(_)) => {
            return Err(sql_err(
                "TOP and LIMIT cannot both bound one query; use one of them",
            ));
        }
        (Some(count), None) => Some(count),
        (None, _) => None,
    };
    let plan = match limit {
        Some(count) => build_limit_offset(plan, &Some(count), &query.offset, fetch, None, false)?,
        None => build_limit_offset(
            plan,
            &query.limit,
            &query.offset,
            fetch,
            top_percent.as_ref(),
            top_percent_with_ties,
        )?,
    };
    // ORDER BY on a column the query does not select: the column rode
    // along through the sort and limit and is dropped here.
    let plan = match visible {
        Some(columns) => LogicalPlan::Project {
            input: Box::new(plan),
            columns,
        },
        None => plan,
    };

    Ok(plan)
}

fn set_expr_to_plan(body: &ast::SetExpr, ctes: &Lowering) -> Result<LogicalPlan> {
    match body {
        ast::SetExpr::Select(select) => select_to_plan(select, ctes),
        ast::SetExpr::Values(values) => {
            let rows = &values.rows;
            if rows.is_empty() {
                return Ok(LogicalPlan::Unnest {
                    expressions: Vec::new(),
                    columns: Vec::new(),
                    with_ordinality: false,
                    ordinality_column: "ordinality".to_owned(),
                    ordinality_start: 1,
                });
            }
            let width = rows[0].len();
            if width == 0 {
                return Err(sql_err("VALUES requires at least one column"));
            }
            if rows.iter().any(|row| row.len() != width) {
                return Err(sql_err("VALUES rows must have the same number of columns"));
            }
            let expressions = (0..width)
                .map(|column| {
                    Ok(Expr::Function {
                        name: "ARRAY".to_owned(),
                        args: rows
                            .iter()
                            .map(|row| ast_projection_expr_to_expr(&row[column]))
                            .collect::<Result<Vec<_>>>()?,
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            Ok(LogicalPlan::Unnest {
                expressions,
                columns: (0..width)
                    .map(|column| format!("column{}", column + 1))
                    .collect(),
                with_ordinality: false,
                ordinality_column: "ordinality".to_owned(),
                ordinality_start: 1,
            })
        }
        ast::SetExpr::SetOperation {
            op,
            left,
            right,
            set_quantifier,
        } => {
            let left_plan = set_expr_to_plan(left, ctes)?;
            let right_plan = set_expr_to_plan(right, ctes)?;
            match op {
                ast::SetOperator::Union => {
                    let all = matches!(set_quantifier, ast::SetQuantifier::All);
                    let plan = LogicalPlan::Union {
                        inputs: vec![left_plan, right_plan],
                        all,
                    };
                    if all {
                        Ok(plan)
                    } else {
                        Ok(LogicalPlan::Distinct {
                            input: Box::new(plan),
                        })
                    }
                }
                ast::SetOperator::Intersect => {
                    let plan = LogicalPlan::Intersect {
                        left: Box::new(left_plan),
                        right: Box::new(right_plan),
                        all: matches!(set_quantifier, ast::SetQuantifier::All),
                    };
                    if !matches!(set_quantifier, ast::SetQuantifier::All) {
                        Ok(LogicalPlan::Distinct {
                            input: Box::new(plan),
                        })
                    } else {
                        Ok(plan)
                    }
                }
                ast::SetOperator::Except => {
                    let plan = LogicalPlan::Except {
                        left: Box::new(left_plan),
                        right: Box::new(right_plan),
                        all: matches!(set_quantifier, ast::SetQuantifier::All),
                    };
                    if !matches!(set_quantifier, ast::SetQuantifier::All) {
                        Ok(LogicalPlan::Distinct {
                            input: Box::new(plan),
                        })
                    } else {
                        Ok(plan)
                    }
                }
            }
        }
        ast::SetExpr::Query(q) => query_to_plan(q, ctes),
        _ => Err(sql_err("unsupported query form")),
    }
}

fn select_to_plan(select: &ast::Select, ctes: &Lowering) -> Result<LogicalPlan> {
    Ok(select_to_plan_with_bindings(select, ctes)?.0)
}

fn resolve_named_window(
    name: &str,
    definitions: &HashMap<String, ast::NamedWindowExpr>,
    visiting: &mut Vec<String>,
) -> Result<ast::WindowSpec> {
    if visiting.iter().any(|candidate| candidate == name) {
        return Err(sql_err(format!(
            "cyclic named window reference involving '{name}'"
        )));
    }
    let definition = definitions
        .get(name)
        .ok_or_else(|| sql_err(format!("unknown named window '{name}'")))?;
    visiting.push(name.to_owned());
    let mut spec = match definition {
        ast::NamedWindowExpr::WindowSpec(spec) => {
            let mut inherited = spec
                .window_name
                .as_ref()
                .map(|parent| resolve_named_window(&parent.value, definitions, visiting))
                .transpose()?
                .unwrap_or(ast::WindowSpec {
                    window_name: None,
                    partition_by: Vec::new(),
                    order_by: Vec::new(),
                    window_frame: None,
                });
            if !spec.partition_by.is_empty() {
                inherited.partition_by = spec.partition_by.clone();
            }
            if !spec.order_by.is_empty() {
                inherited.order_by = spec.order_by.clone();
            }
            if spec.window_frame.is_some() {
                inherited.window_frame = spec.window_frame.clone();
            }
            inherited
        }
        ast::NamedWindowExpr::NamedWindow(parent) => {
            resolve_named_window(&parent.value, definitions, visiting)?
        }
    };
    visiting.pop();
    // The name is useful only while resolving the declaration. Keeping it in
    // the expanded spec would make the normal WindowSpec path try to resolve
    // it again, so the physical planner receives a fully concrete definition.
    spec.window_name = None;
    Ok(spec)
}

/// Expand the SQL `WINDOW name AS (...)` shorthand before lowering expressions.
/// The normal expression lowerer deliberately accepts only concrete specs; doing
/// this at the AST boundary keeps that invariant while supporting direct and
/// chained named-window declarations.
fn expand_named_windows(select: &ast::Select) -> Result<ast::Select> {
    if select.named_window.is_empty() {
        return Ok(select.clone());
    }
    let definitions = select
        .named_window
        .iter()
        .map(|definition| (definition.0.value.clone(), definition.1.clone()))
        .collect::<HashMap<_, _>>();
    let mut expanded = select.clone();
    let mut error = None;
    let mut rewrite = |expr: &mut ast::Expr| {
        let ast::Expr::Function(function) = expr else {
            return ControlFlow::<()>::Continue(());
        };
        let Some(ast::WindowType::NamedWindow(name)) = &function.over else {
            return ControlFlow::Continue(());
        };
        match resolve_named_window(&name.value, &definitions, &mut Vec::new()) {
            Ok(spec) => function.over = Some(ast::WindowType::WindowSpec(spec)),
            Err(err) => {
                error = Some(err);
                return ControlFlow::Break(());
            }
        }
        ControlFlow::Continue(())
    };
    let _ = visit_expressions_mut(&mut expanded, &mut rewrite);
    error.map_or(Ok(expanded), Err)
}

fn select_to_plan_with_bindings(
    select: &ast::Select,
    ctes: &Lowering,
) -> Result<(LogicalPlan, ExpressionBindings)> {
    let select = expand_named_windows(select)?;
    reject_having_aggregate_alias(&select)?;
    if select.into.is_some() {
        return Err(sql_err(
            "SELECT INTO is not supported; it requires transactional table creation and insertion",
        ));
    }
    let qualify = select.qualify.as_ref().map(ast_expr_to_expr).transpose()?;
    // Projection scalar subqueries are lowered after the outer aggregation and
    // window stages.  That keeps their single-row relation available to the
    // final projection without making it a grouping key or aggregate input.
    let (projection, projection_scalars) = replace_projection_scalars(&select, ctes)?;
    let mut aliases = Vec::new();
    for item in &projection {
        if let ast::SelectItem::ExprWithAlias { expr, alias } = item {
            aliases.push((Expr::Column(alias.value.clone()), ast_expr_to_expr(expr)?));
        }
    }
    let qualify = qualify.map(|predicate| replace_bound_expression(predicate, &aliases));
    let plan = build_from_clause(&select, ctes)?;
    let plan = build_where(plan, &select, ctes)?;

    let has_aggregates = select.projection.iter().any(contains_aggregate_select_item)
        || select.having.as_ref().is_some_and(contains_aggregate_expr)
        || matches!(&select.group_by, ast::GroupByExpr::Expressions(exprs, _) if !exprs.is_empty())
        || matches!(&select.group_by, ast::GroupByExpr::All(_));

    if select
        .projection
        .iter()
        .any(contains_nested_aggregate_select_item)
        || select
            .having
            .as_ref()
            .is_some_and(contains_nested_aggregate_expr)
    {
        return Err(KaveonError::NestedAggregation);
    }

    let plan = if has_aggregates {
        build_aggregate(plan, &select, ctes.approximate)?
    } else {
        plan
    };

    let (plan, having_scalars) = build_having(plan, &select, ctes)?;

    let window_exprs = collect_window_exprs(&select)?;
    let plan = if window_exprs.is_empty() {
        plan
    } else {
        LogicalPlan::Window {
            input: Box::new(plan),
            window_exprs,
        }
    };

    // QUALIFY runs after window evaluation and before the final projection,
    // matching Trino's evaluation order. Window expressions resolve through
    // the names materialized by the Window operator.
    let plan = if let Some(predicate) = qualify {
        LogicalPlan::Filter {
            input: Box::new(plan),
            predicate,
        }
    } else {
        plan
    };

    let plan = attach_projection_scalars(plan, projection_scalars);
    let plan = build_projection(plan, &projection, has_aggregates)?;

    let plan = if matches!(select.distinct, Some(ast::Distinct::Distinct)) {
        LogicalPlan::Distinct {
            input: Box::new(plan),
        }
    } else {
        plan
    };

    // Every aggregate is lowered to a named column when something above
    // the aggregate must find it by name: a HAVING that compares with a
    // scalar subquery references the aggregate's output across the join
    // that carries the subquery's value, and a projection that computes
    // with an aggregate (`0.2 * avg(x)`) evaluates the expression over the
    // aggregate's output rather than the aggregate itself.
    let force = !having_scalars.is_empty() || select.projection.iter().any(computes_with_aggregate);
    let (plan, bindings) = lower_aggregate_expressions(plan, force)?;
    Ok((attach_having_scalars(plan, having_scalars), bindings))
}

fn replace_projection_scalars(
    select: &ast::Select,
    ctes: &Lowering,
) -> Result<(Vec<ast::SelectItem>, Vec<LogicalPlan>)> {
    let mut projection = Vec::with_capacity(select.projection.len());
    let mut scalars = Vec::new();
    for item in &select.projection {
        let item = match item {
            ast::SelectItem::UnnamedExpr(expr) => ast::SelectItem::UnnamedExpr(
                replace_scalar_subqueries(expr, ctes, &mut |scalar| scalars.push(scalar))?,
            ),
            ast::SelectItem::ExprWithAlias { expr, alias } => ast::SelectItem::ExprWithAlias {
                expr: replace_scalar_subqueries(expr, ctes, &mut |scalar| scalars.push(scalar))?,
                alias: alias.clone(),
            },
            other => other.clone(),
        };
        projection.push(item);
    }
    Ok((projection, scalars))
}

fn attach_projection_scalars(plan: LogicalPlan, scalars: Vec<LogicalPlan>) -> LogicalPlan {
    scalars
        .into_iter()
        .fold(plan, |left, right| LogicalPlan::Join {
            left: Box::new(left),
            right: Box::new(right),
            // A scalar subquery with no rows evaluates to NULL.  Keep the
            // outer row and null-extend the scalar column instead of letting
            // a CROSS JOIN silently discard it.
            join_type: JoinType::Left,
            condition: Some(Expr::Literal(ScalarValue::Bool(true))),
            assert_single_match: true,
            using_columns: None,
            distribution: JoinDistribution::Partitioned,
        })
}

/// A projected item that is an expression over an aggregate, rather than
/// an aggregate (or an aliased aggregate) itself.
fn computes_with_aggregate(item: &ast::SelectItem) -> bool {
    let expr = match item {
        ast::SelectItem::UnnamedExpr(expr) | ast::SelectItem::ExprWithAlias { expr, .. } => expr,
        _ => return false,
    };
    let expr = match expr {
        ast::Expr::Nested(inner) => inner.as_ref(),
        other => other,
    };
    !matches!(expr, ast::Expr::Function(_)) && contains_aggregate_expr(expr)
}

/// The scalar subqueries of a HAVING join the aggregate's output below the
/// filter. A left join preserves the outer aggregate row when a scalar
/// subquery returns no rows, as SQL requires, and supplies NULL to HAVING.
fn attach_having_scalars(plan: LogicalPlan, scalars: Vec<LogicalPlan>) -> LogicalPlan {
    if scalars.is_empty() {
        return plan;
    }
    match plan {
        // The first filter from the top is the HAVING: WHERE sits below
        // the aggregate.
        LogicalPlan::Filter { input, predicate } => {
            let mut input = *input;
            for scalar in scalars {
                input = LogicalPlan::Join {
                    left: Box::new(input),
                    right: Box::new(scalar),
                    join_type: JoinType::Left,
                    condition: Some(Expr::Literal(ScalarValue::Bool(true))),
                    assert_single_match: true,
                    using_columns: None,
                    distribution: JoinDistribution::Partitioned,
                };
            }
            LogicalPlan::Filter {
                input: Box::new(input),
                predicate: bind_count_star(predicate),
            }
        }
        LogicalPlan::Project { input, columns } => LogicalPlan::Project {
            input: Box::new(attach_having_scalars(*input, scalars)),
            columns,
        },
        LogicalPlan::Distinct { input } => LogicalPlan::Distinct {
            input: Box::new(attach_having_scalars(*input, scalars)),
        },
        LogicalPlan::Window {
            input,
            window_exprs,
        } => LogicalPlan::Window {
            input: Box::new(attach_having_scalars(*input, scalars)),
            window_exprs,
        },
        other => other,
    }
}

/// `COUNT(*)` has no argument to lower, so a HAVING that carries it
/// across the scalar join names its output column directly.
fn bind_count_star(expr: Expr) -> Expr {
    let bind = |expr: Box<Expr>| Box::new(bind_count_star(*expr));
    match expr {
        Expr::Function { name, args }
            if name == "COUNT" && matches!(args.as_slice(), [Expr::Star]) =>
        {
            Expr::Column("count_*".into())
        }
        Expr::BinaryOp { left, op, right } => Expr::BinaryOp {
            left: bind(left),
            op,
            right: bind(right),
        },
        Expr::And(left, right) => Expr::And(bind(left), bind(right)),
        Expr::Or(left, right) => Expr::Or(bind(left), bind(right)),
        Expr::Not(inner) => Expr::Not(bind(inner)),
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => Expr::Between {
            expr: bind(expr),
            low: bind(low),
            high: bind(high),
            negated,
        },
        other => other,
    }
}

fn build_from_clause(select: &ast::Select, ctes: &Lowering) -> Result<LogicalPlan> {
    if select.from.is_empty() {
        // Trino permits scalar SELECT statements without a relation, for
        // example `SELECT 1` and `SELECT current_date`.  Represent the
        // implicit single row as a one-element UNNEST relation so the normal
        // projection, ordering, limit, and distributed fragment machinery can
        // evaluate the SELECT exactly once without inventing a storage table.
        return Ok(LogicalPlan::Unnest {
            expressions: vec![Expr::Function {
                name: "ARRAY".into(),
                args: vec![Expr::Literal(kaveon_core::ScalarValue::Int64(0))],
            }],
            columns: vec!["_kaveon_unit".into()],
            with_ordinality: false,
            ordinality_column: "_kaveon_ordinality".into(),
            ordinality_start: 1,
        });
    }
    let mut inputs = select.from.iter();
    let first = inputs.next().expect("FROM was checked as non-empty");
    let mut plan = table_factor_to_plan(
        &first.relation,
        ctes,
        !first.joins.is_empty() || select.from.len() > 1,
    )?;
    plan = apply_joins(plan, &first.joins, ctes)?;
    for input in inputs {
        let right = apply_joins(
            table_factor_to_plan(&input.relation, ctes, true)?,
            &input.joins,
            ctes,
        )?;
        plan = LogicalPlan::Join {
            left: Box::new(plan),
            right: Box::new(right),
            join_type: JoinType::Cross,
            condition: None,
            assert_single_match: false,
            using_columns: None,
            distribution: JoinDistribution::Partitioned,
        };
    }
    Ok(plan)
}

fn is_array_unnest_expression(expression: &Expr) -> bool {
    matches!(expression, Expr::Column(_))
        || matches!(
            expression,
            Expr::Cast {
                data_type: CastTarget::Array(_),
                ..
            }
        )
        || matches!(
            expression,
            Expr::Cast {
                data_type: CastTarget::Map { .. },
                ..
            }
        )
        || matches!(
            expression,
            Expr::Function { name, .. }
                if name.eq_ignore_ascii_case("ARRAY")
                    // SEQUENCE is a first-class Trino array constructor.  It
                    // is evaluated by the expression engine into a typed
                    // LIST, so it is safe to use as a row-producing input.
                    || name.eq_ignore_ascii_case("SEQUENCE")
                    // These functions are also typed LIST producers. Keep
                    // the allow-list explicit so scalar functions and
                    // arbitrary table functions remain fail-closed.
                    || name.eq_ignore_ascii_case("ARRAY_CONCAT")
                    || name.eq_ignore_ascii_case("ARRAY_APPEND")
                    || name.eq_ignore_ascii_case("ARRAY_DISTINCT")
                    || name.eq_ignore_ascii_case("ARRAY_FLATTEN")
                    || name.eq_ignore_ascii_case("ARRAY_REPEAT")
                    || name.eq_ignore_ascii_case("REPEAT")
                    || name.eq_ignore_ascii_case("ARRAY_PREPEND")
                    || name.eq_ignore_ascii_case("ARRAY_REMOVE")
                    || name.eq_ignore_ascii_case("ARRAY_REVERSE")
                    || name.eq_ignore_ascii_case("ARRAY_SLICE")
                    || name.eq_ignore_ascii_case("ARRAY_SORT")
                    || name.eq_ignore_ascii_case("ARRAY_SORT_DESC")
                    || name.eq_ignore_ascii_case("ARRAY_ZIP")
                    || name.eq_ignore_ascii_case("MAP_KEYS")
                    || name.eq_ignore_ascii_case("MAP_VALUES")
                    || name.eq_ignore_ascii_case("MAP_ENTRIES")
                    || name.eq_ignore_ascii_case("ARRAY_HISTOGRAM")
                    || name.eq_ignore_ascii_case("BING_TILES_AROUND")
                    || name.eq_ignore_ascii_case("GEOMETRY_TO_BING_TILES")
                    || name.eq_ignore_ascii_case("SPLIT")
                    || name.eq_ignore_ascii_case("TSQL_STRING_SPLIT")
                    || name.eq_ignore_ascii_case("MAP")
        )
}

fn validate_tsql_string_split_separator(expressions: &[Expr]) -> Result<()> {
    // SQL Server and Fabric define STRING_SPLIT's separator as one character.
    // SPLIT is more general, so an invalid literal must not silently acquire
    // SPLIT's multi-character or empty-separator semantics.
    let Some(Expr::Literal(ScalarValue::Utf8(separator))) = expressions.get(1) else {
        return Ok(());
    };
    if separator.chars().count() != 1 || separator.contains('\0') {
        return Err(sql_err(
            "STRING_SPLIT separator must be one non-NUL character",
        ));
    }
    Ok(())
}

/// Trino exposes maps directly to `UNNEST`, yielding one row field for the
/// key and one for the value. The execution operator already handles the
/// `MAP_ENTRIES` list-of-row representation, so normalize only the explicit
/// map constructor here; arbitrary table functions remain rejected.
fn normalize_unnest_expression(expression: Expr) -> Expr {
    match expression {
        Expr::Function { name, args } if name.eq_ignore_ascii_case("REPEAT") => Expr::Function {
            name: "ARRAY_REPEAT".into(),
            args,
        },
        other => normalize_unnest_expression_inner(other),
    }
}

fn normalize_unnest_expression_inner(expression: Expr) -> Expr {
    match expression {
        Expr::Cast {
            expr,
            data_type: data_type @ CastTarget::Map { .. },
        } => Expr::Function {
            name: "MAP_ENTRIES".into(),
            args: vec![Expr::Cast { expr, data_type }],
        },
        Expr::Function { name, args } if name.eq_ignore_ascii_case("MAP") => Expr::Function {
            name: "MAP_ENTRIES".into(),
            args: vec![Expr::Function { name, args }],
        },
        Expr::Function { name, args } if name.eq_ignore_ascii_case("ARRAY_HISTOGRAM") => {
            Expr::Function {
                name: "MAP_ENTRIES".into(),
                args: vec![Expr::Function { name, args }],
            }
        }
        expression => expression,
    }
}

fn sequence_table(
    call: &ast::Function,
    alias: Option<&ast::TableAlias>,
    joining: bool,
) -> Result<LogicalPlan> {
    use ast::{FunctionArg, FunctionArgExpr};
    let ast::FunctionArguments::List(list) = &call.args else {
        return Err(sql_err("expected sequence arguments"));
    };
    if !list.clauses.is_empty()
        || list.duplicate_treatment.is_some()
        || call.filter.is_some()
        || call.over.is_some()
        || !call.within_group.is_empty()
        || call.null_treatment.is_some()
        || !matches!(call.parameters, ast::FunctionArguments::None)
    {
        return Err(sql_err("unsupported sequence modifier"));
    }
    if list.args.len() > 3 {
        return Err(KaveonError::InvalidArguments(
            "sequence accepts at most three arguments".into(),
        ));
    }
    let mut values = [None, None, None];
    let named = matches!(list.args.first(), Some(FunctionArg::Named { .. }));
    for (i, arg) in list.args.iter().enumerate() {
        let (index, value) = match arg {
            FunctionArg::Unnamed(value) if !named => (i, value),
            FunctionArg::Named { name, arg, .. } if named => {
                let index = ["start", "stop", "step"]
                    .iter()
                    .position(|key| name.value.eq_ignore_ascii_case(key))
                    .ok_or_else(|| {
                        KaveonError::InvalidFunctionArgument(format!(
                            "unknown sequence argument {name}"
                        ))
                    })?;
                (index, arg)
            }
            _ => {
                return Err(KaveonError::InvalidArguments(
                    "use either named or positional sequence arguments".into(),
                ));
            }
        };
        if values[index].is_some() {
            return Err(KaveonError::InvalidFunctionArgument(
                "duplicate sequence argument".into(),
            ));
        }
        let FunctionArgExpr::Expr(expr) = value else {
            return Err(sql_err("expected a scalar sequence bound"));
        };
        let bound = ast_expr_to_expr(expr)?;
        if expression_contains_column(&bound) {
            return Err(sql_err("sequence bounds must be constant"));
        }
        values[index] = Some(bound);
    }
    let [start, stop, step] = values;
    let args = vec![
        start.unwrap_or(Expr::Literal(ScalarValue::Int64(0))),
        stop.ok_or_else(|| KaveonError::MissingArgument("sequence requires stop".into()))?,
        step.unwrap_or(Expr::Literal(ScalarValue::Int64(1))),
    ];
    if alias.is_some_and(|a| a.columns.len() > 1) {
        return Err(sql_err("sequence exposes one column"));
    }
    let column = alias
        .and_then(|a| a.columns.first())
        .map(|c| c.name.value.clone())
        .unwrap_or_else(|| "sequential_number".into());
    let source = LogicalPlan::Unnest {
        expressions: vec![Expr::Function {
            name: "$SEQUENCE_TABLE".into(),
            args,
        }],
        columns: vec![column.clone()],
        with_ordinality: false,
        ordinality_column: "ordinality".into(),
        ordinality_start: 1,
    };
    // The binder resolves relation qualifiers on projected aliases.
    if joining && let Some(a) = alias {
        return Ok(LogicalPlan::Project {
            input: Box::new(source),
            columns: vec![Expr::Alias {
                name: format!("{}.{column}", a.name.value),
                expr: Box::new(Expr::Column(column)),
            }],
        });
    }
    Ok(source)
}

fn table_factor_to_plan(
    factor: &ast::TableFactor,
    ctes: &Lowering,
    joining: bool,
) -> Result<LogicalPlan> {
    match factor {
        ast::TableFactor::TableFunction {
            expr: ast::Expr::Function(call),
            alias,
        } if call.name.to_string().eq_ignore_ascii_case("sequence") => {
            sequence_table(call, alias.as_ref(), joining)
        }
        ast::TableFactor::Table {
            name,
            alias,
            args,
            with_ordinality,
            ..
        } => {
            let table_name = name.to_string();
            let alias_name = alias.as_ref().map(|a| a.name.value.clone());
            if table_name
                .rsplit('.')
                .next()
                .is_some_and(|name| name.eq_ignore_ascii_case("UNNEST"))
            {
                let args = args
                    .as_ref()
                    .ok_or_else(|| sql_err("UNNEST in FROM requires an ARRAY expression"))?;
                if args.args.is_empty() {
                    return Err(sql_err(
                        "UNNEST in FROM requires at least one ARRAY expression",
                    ));
                }
                let expressions = args
                    .args
                    .iter()
                    .map(|argument| {
                        let ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(array)) = argument
                        else {
                            return Err(sql_err("UNNEST in FROM requires an expression"));
                        };
                        let expression = normalize_unnest_expression(ast_expr_to_expr(array)?);
                        if !is_array_unnest_expression(&expression) {
                            return Err(sql_err("UNNEST in FROM requires an ARRAY expression"));
                        }
                        Ok(expression)
                    })
                    .collect::<Result<Vec<_>>>()?;
                if expressions.iter().any(expression_contains_column) {
                    return Err(sql_err("correlated UNNEST requires CROSS JOIN LATERAL"));
                }
                let output_aliases = alias
                    .as_ref()
                    .map(|alias| {
                        alias
                            .columns
                            .len()
                            .saturating_sub(usize::from(*with_ordinality))
                    })
                    .unwrap_or(expressions.len());
                let columns = alias
                    .as_ref()
                    .map(|alias| {
                        if output_aliases > expressions.len() {
                            alias
                                .columns
                                .iter()
                                .take(output_aliases)
                                .map(|column| column.name.value.clone())
                                .collect()
                        } else {
                            expressions
                                .iter()
                                .enumerate()
                                .map(|(index, _)| {
                                    alias
                                        .columns
                                        .get(index)
                                        .map(|column| column.name.value.clone())
                                        .unwrap_or_else(|| {
                                            if index == 0 {
                                                "unnest".to_owned()
                                            } else {
                                                format!("unnest_{}", index + 1)
                                            }
                                        })
                                })
                                .collect()
                        }
                    })
                    .unwrap_or_else(|| {
                        (0..expressions.len())
                            .map(|index| {
                                if index == 0 {
                                    "unnest".to_owned()
                                } else {
                                    format!("unnest_{}", index + 1)
                                }
                            })
                            .collect()
                    });
                let ordinality_column = alias
                    .as_ref()
                    .and_then(|alias| alias.columns.get(output_aliases))
                    .map(|column| column.name.value.clone())
                    .unwrap_or_else(|| "ordinality".to_owned());
                return Ok(LogicalPlan::Unnest {
                    expressions,
                    columns,
                    with_ordinality: *with_ordinality,
                    ordinality_column,
                    ordinality_start: 1,
                });
            }
            if table_name
                .rsplit('.')
                .next()
                .is_some_and(|name| name.eq_ignore_ascii_case("STRING_SPLIT"))
            {
                let function = args
                    .as_ref()
                    .ok_or_else(|| sql_err("STRING_SPLIT requires a string and separator"))?;
                if !(function.args.len() == 2 || function.args.len() == 3) {
                    return Err(sql_err(
                        "STRING_SPLIT requires a string and separator, with optional literal ordinal mode",
                    ));
                }
                let expressions = function
                    .args
                    .iter()
                    .take(2)
                    .map(|argument| {
                        let ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(value)) = argument
                        else {
                            return Err(sql_err("STRING_SPLIT arguments must be expressions"));
                        };
                        ast_expr_to_expr(value)
                    })
                    .collect::<Result<Vec<_>>>()?;
                validate_tsql_string_split_separator(&expressions)?;
                let with_ordinality = if let Some(argument) = function.args.get(2) {
                    let ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(value)) = argument
                    else {
                        return Err(sql_err("STRING_SPLIT ordinal mode must be literal 0 or 1"));
                    };
                    match ast_expr_to_expr(value)? {
                        Expr::Literal(ScalarValue::Int64(0)) => false,
                        Expr::Literal(ScalarValue::Int64(1)) => true,
                        _ => {
                            return Err(sql_err(
                                "STRING_SPLIT ordinal mode must be literal 0 or 1",
                            ));
                        }
                    }
                } else {
                    false
                };
                let split = Expr::Function {
                    name: "TSQL_STRING_SPLIT".into(),
                    args: expressions,
                };
                if expression_contains_column(&split) {
                    return Err(sql_err(
                        "correlated STRING_SPLIT requires CROSS JOIN LATERAL",
                    ));
                }
                let columns = alias
                    .as_ref()
                    .and_then(|alias| alias.columns.first())
                    .map(|column| vec![column.name.value.clone()])
                    .unwrap_or_else(|| vec!["value".to_owned()]);
                let ordinality_column = alias
                    .as_ref()
                    .and_then(|alias| alias.columns.get(1))
                    .map(|column| column.name.value.clone())
                    .unwrap_or_else(|| "ordinal".to_owned());
                if alias.as_ref().is_some_and(|alias| {
                    !alias.columns.is_empty()
                        && alias.columns.len() != usize::from(with_ordinality) + 1
                }) {
                    return Err(sql_err(
                        "STRING_SPLIT alias must expose value and optional ordinal columns",
                    ));
                }
                return Ok(LogicalPlan::Unnest {
                    expressions: vec![split],
                    columns,
                    with_ordinality,
                    ordinality_column,
                    ordinality_start: 1,
                });
            }
            // DuckDB's sqlparser dialect tokenizes row-producing UNNEST in
            // FROM as a table-shaped factor. Handle its function arguments
            // before ordinary table resolution so it cannot become a scan of
            // a table named UNNEST.
            let lookup = alias_name.as_deref().unwrap_or(&table_name).to_lowercase();
            if let Some(cte_query) = ctes
                .ctes
                .get(&table_name.to_lowercase())
                .or_else(|| ctes.ctes.get(&lookup))
            {
                // Preserve a nested WITH clause in the CTE body.  Rebuilding
                // the query with `with: None` made an otherwise valid nested
                // CTE resolve as a physical table instead of its local
                // definition.
                if ctes.active_ctes.borrow().contains(&cte_query.id) {
                    return Err(sql_err(format!(
                        "recursive reference to non-recursive CTE '{}'",
                        table_name
                    )));
                }
                ctes.active_ctes.borrow_mut().push(cte_query.id);
                let lowered = query_to_plan(&cte_query.query, ctes);
                ctes.active_ctes.borrow_mut().pop();
                let mut plan = lowered?;
                if !cte_query.columns.is_empty()
                    && let Some(columns) = plan_output_columns(&plan)
                {
                    if cte_query.columns.len() != columns.len() {
                        return Err(sql_err("CTE alias column count does not match relation"));
                    }
                    plan = LogicalPlan::Project {
                        input: Box::new(plan),
                        columns: columns
                            .into_iter()
                            .zip(cte_query.columns.iter())
                            .map(|(column, name)| Expr::Alias {
                                expr: Box::new(Expr::Column(column)),
                                name: name.clone(),
                            })
                            .collect(),
                    };
                }
                // Inlining a CTE must preserve its relation name for join key resolution.
                if let Some(qualifier) = alias_name
                    .as_deref()
                    .or(joining.then_some(table_name.as_str()))
                {
                    let aliases = alias.as_ref().map_or(&[][..], |a| a.columns.as_slice());
                    if aliases.is_empty()
                        && let LogicalPlan::Scan {
                            alias: ref mut scan_alias,
                            ..
                        } = plan
                    {
                        *scan_alias = Some(qualifier.to_owned());
                    } else if let Some(columns) = plan_output_columns(&plan) {
                        let names = if aliases.is_empty() {
                            columns
                                .iter()
                                .map(|column| {
                                    column.rsplit('.').next().unwrap_or(column).to_owned()
                                })
                                .collect::<Vec<_>>()
                        } else {
                            aliases
                                .iter()
                                .map(|column| column.name.value.clone())
                                .collect::<Vec<_>>()
                        };
                        if names.len() != columns.len() {
                            return Err(sql_err("CTE alias column count does not match relation"));
                        }
                        plan = LogicalPlan::Project {
                            input: Box::new(plan),
                            columns: columns
                                .into_iter()
                                .zip(names)
                                .map(|(column, name)| Expr::Alias {
                                    expr: Box::new(Expr::Column(column)),
                                    name: format!("{qualifier}.{name}"),
                                })
                                .collect(),
                        };
                    }
                }
                Ok(plan)
            } else {
                Ok(LogicalPlan::Scan {
                    table: table_name,
                    alias: alias_name,
                    columns: None,
                })
            }
        }
        ast::TableFactor::Derived {
            subquery, alias, ..
        } => {
            let mut plan = query_to_plan(subquery, ctes)?;
            // A derived column list names the output slots by position, including
            // computed slots which have no SQL name to bind in a second projection.
            if let Some(alias) = alias
                && !alias.columns.is_empty()
                && let LogicalPlan::Project { columns, .. } = &mut plan
                && columns.iter().all(|column| match column {
                    Expr::Star => false,
                    Expr::Column(name) => !name.ends_with(".*"),
                    _ => true,
                })
            {
                if alias.columns.len() != columns.len() {
                    return Err(sql_err(format!(
                        "derived relation alias has {} columns but the relation has {}",
                        alias.columns.len(),
                        columns.len()
                    )));
                }
                *columns = std::mem::take(columns)
                    .into_iter()
                    .zip(&alias.columns)
                    .map(|(column, alias_column)| Expr::Alias {
                        expr: match column {
                            Expr::Alias { expr, .. } => expr,
                            value => Box::new(value),
                        },
                        name: format!("{}.{}", alias.name.value, alias_column.name.value),
                    })
                    .collect();
                return Ok(plan);
            }
            if let Some(alias) = alias
                && !alias.columns.is_empty()
                && let LogicalPlan::Unnest { columns, .. } = &mut plan
            {
                if alias.columns.len() != columns.len() {
                    return Err(sql_err(format!(
                        "derived relation alias has {} columns but the relation has {}",
                        alias.columns.len(),
                        columns.len()
                    )));
                }
                *columns = alias
                    .columns
                    .iter()
                    .map(|column| column.name.value.clone())
                    .collect();
            }
            if let Some(alias) = alias
                && !alias.columns.is_empty()
                && !matches!(
                    plan,
                    LogicalPlan::Unnest { ref expressions, .. }
                        if expressions.iter().any(expression_contains_column)
                )
                && let Some(columns) = plan_output_columns(&plan)
            {
                if alias.columns.len() != columns.len() {
                    return Err(sql_err(format!(
                        "derived relation alias has {} columns but the relation has {}",
                        alias.columns.len(),
                        columns.len()
                    )));
                }
                plan = LogicalPlan::Project {
                    input: Box::new(plan),
                    columns: columns
                        .into_iter()
                        .zip(alias.columns.iter())
                        .map(|(column, alias_column)| Expr::Alias {
                            expr: Box::new(Expr::Column(column)),
                            name: format!("{}.{}", alias.name.value, alias_column.name.value),
                        })
                        .collect(),
                };
            }
            if let Some(alias) = alias
                && alias.columns.is_empty()
                && let LogicalPlan::Scan {
                    alias: scan_alias, ..
                } = &mut plan
            {
                *scan_alias = Some(alias.name.value.clone());
            }
            if let Some(alias) = alias
                && alias.columns.is_empty()
                && let LogicalPlan::Project { input, columns } = &mut plan
                && columns.len() == 1
                && matches!(columns.first(), Some(Expr::Star))
                && let LogicalPlan::Scan {
                    alias: scan_alias, ..
                } = input.as_mut()
            {
                *scan_alias = Some(alias.name.value.clone());
            }
            if let Some(alias) = alias
                && alias.columns.is_empty()
                && let Some(columns) = plan_output_columns(&plan)
            {
                plan = LogicalPlan::Project {
                    input: Box::new(plan),
                    columns: columns
                        .into_iter()
                        .map(|column| Expr::Alias {
                            expr: Box::new(Expr::Column(column.clone())),
                            name: format!("{}.{}", alias.name.value, column),
                        })
                        .collect(),
                };
            }
            Ok(plan)
        }
        ast::TableFactor::Function {
            name,
            args,
            alias,
            lateral,
            ..
        } if name
            .0
            .last()
            .is_some_and(|part| part.value.eq_ignore_ascii_case("UNNEST")) =>
        {
            if args.is_empty() {
                return Err(sql_err(
                    "UNNEST in FROM requires at least one ARRAY expression",
                ));
            }
            let expressions = args
                .iter()
                .map(|argument| {
                    let ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(array)) = argument
                    else {
                        return Err(sql_err("UNNEST in FROM requires an expression"));
                    };
                    let expression = normalize_unnest_expression(ast_expr_to_expr(array)?);
                    if !is_array_unnest_expression(&expression) {
                        return Err(sql_err("UNNEST in FROM requires an ARRAY expression"));
                    }
                    Ok(expression)
                })
                .collect::<Result<Vec<_>>>()?;
            if expressions.iter().any(expression_contains_column) && !*lateral {
                return Err(sql_err("correlated UNNEST requires CROSS JOIN LATERAL"));
            }
            let columns = alias
                .as_ref()
                .map(|alias| {
                    if alias.columns.len() > expressions.len() {
                        alias
                            .columns
                            .iter()
                            .map(|column| column.name.value.clone())
                            .collect()
                    } else {
                        expressions
                            .iter()
                            .enumerate()
                            .map(|(index, _)| {
                                alias
                                    .columns
                                    .get(index)
                                    .map(|column| column.name.value.clone())
                                    .unwrap_or_else(|| {
                                        if index == 0 {
                                            "unnest".to_owned()
                                        } else {
                                            format!("unnest_{}", index + 1)
                                        }
                                    })
                            })
                            .collect()
                    }
                })
                .unwrap_or_else(|| {
                    (0..expressions.len())
                        .map(|index| {
                            if index == 0 {
                                "unnest".to_owned()
                            } else {
                                format!("unnest_{}", index + 1)
                            }
                        })
                        .collect()
                });
            let ordinality_column = alias
                .as_ref()
                .and_then(|alias| alias.columns.get(expressions.len()))
                .map(|column| column.name.value.clone())
                .unwrap_or_else(|| "ordinality".to_owned());
            Ok(LogicalPlan::Unnest {
                expressions,
                columns,
                with_ordinality: false,
                ordinality_column,
                ordinality_start: 1,
            })
        }
        ast::TableFactor::Function {
            name,
            args,
            alias,
            lateral,
            ..
        } if name
            .0
            .last()
            .is_some_and(|part| part.value.eq_ignore_ascii_case("STRING_SPLIT")) =>
        {
            if !(args.len() == 2 || args.len() == 3) {
                return Err(sql_err(
                    "STRING_SPLIT requires a string and separator, with optional literal ordinal mode",
                ));
            }
            let expressions = args
                .iter()
                .take(2)
                .map(|argument| {
                    let ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(value)) = argument
                    else {
                        return Err(sql_err("STRING_SPLIT arguments must be expressions"));
                    };
                    ast_expr_to_expr(value)
                })
                .collect::<Result<Vec<_>>>()?;
            validate_tsql_string_split_separator(&expressions)?;
            let with_ordinality = if let Some(argument) = args.get(2) {
                let ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(value)) = argument else {
                    return Err(sql_err("STRING_SPLIT ordinal mode must be literal 0 or 1"));
                };
                match ast_expr_to_expr(value)? {
                    Expr::Literal(ScalarValue::Int64(0)) => false,
                    Expr::Literal(ScalarValue::Int64(1)) => true,
                    _ => {
                        return Err(sql_err("STRING_SPLIT ordinal mode must be literal 0 or 1"));
                    }
                }
            } else {
                false
            };
            let split = Expr::Function {
                name: "TSQL_STRING_SPLIT".into(),
                args: expressions,
            };
            if expression_contains_column(&split) && !*lateral {
                return Err(sql_err(
                    "correlated STRING_SPLIT requires CROSS JOIN LATERAL",
                ));
            }
            let columns = alias
                .as_ref()
                .and_then(|alias| alias.columns.first())
                .map(|column| vec![column.name.value.clone()])
                .unwrap_or_else(|| vec!["value".to_owned()]);
            let ordinality_column = alias
                .as_ref()
                .and_then(|alias| alias.columns.get(1))
                .map(|column| column.name.value.clone())
                .unwrap_or_else(|| "ordinal".to_owned());
            if alias.as_ref().is_some_and(|alias| {
                !alias.columns.is_empty() && alias.columns.len() != usize::from(with_ordinality) + 1
            }) {
                return Err(sql_err(
                    "STRING_SPLIT alias must expose value and optional ordinal columns",
                ));
            }
            Ok(LogicalPlan::Unnest {
                expressions: vec![split],
                columns,
                with_ordinality,
                ordinality_column,
                ordinality_start: 1,
            })
        }
        ast::TableFactor::UNNEST {
            alias,
            array_exprs,
            with_offset,
            with_offset_alias,
            with_ordinality,
            ..
        } => {
            if array_exprs.is_empty() {
                return Err(sql_err(
                    "UNNEST in FROM requires at least one ARRAY expression",
                ));
            }
            let expressions = array_exprs
                .iter()
                .map(ast_expr_to_expr)
                .map(|expression| expression.map(normalize_unnest_expression))
                .collect::<Result<Vec<_>>>()?;
            if expressions
                .iter()
                .any(|expression| !is_array_unnest_expression(expression))
            {
                return Err(sql_err("UNNEST in FROM requires an ARRAY expression"));
            }
            let output_aliases = alias
                .as_ref()
                .map(|alias| {
                    alias
                        .columns
                        .len()
                        .saturating_sub(usize::from(*with_offset || *with_ordinality))
                })
                .unwrap_or(expressions.len());
            let columns = alias
                .as_ref()
                .map(|alias| {
                    if output_aliases > expressions.len() {
                        alias
                            .columns
                            .iter()
                            .take(output_aliases)
                            .map(|column| column.name.value.clone())
                            .collect()
                    } else {
                        expressions
                            .iter()
                            .enumerate()
                            .map(|(index, _)| {
                                alias
                                    .columns
                                    .get(index)
                                    .map(|column| column.name.value.clone())
                                    .unwrap_or_else(|| {
                                        if index == 0 {
                                            "unnest".to_owned()
                                        } else {
                                            format!("unnest_{}", index + 1)
                                        }
                                    })
                            })
                            .collect()
                    }
                })
                .unwrap_or_else(|| {
                    (0..expressions.len())
                        .map(|index| {
                            if index == 0 {
                                "unnest".to_owned()
                            } else {
                                format!("unnest_{}", index + 1)
                            }
                        })
                        .collect()
                });
            let ordinality_column = if *with_offset {
                with_offset_alias
                    .as_ref()
                    .map(|column| column.value.clone())
                    .or_else(|| {
                        alias
                            .as_ref()
                            .and_then(|alias| alias.columns.get(output_aliases))
                            .map(|column| column.name.value.clone())
                    })
                    .unwrap_or_else(|| "offset".to_owned())
            } else {
                alias
                    .as_ref()
                    .and_then(|alias| alias.columns.get(output_aliases))
                    .map(|column| column.name.value.clone())
                    .unwrap_or_else(|| "ordinality".to_owned())
            };
            Ok(LogicalPlan::Unnest {
                expressions,
                columns,
                with_ordinality: *with_ordinality || *with_offset,
                ordinality_column,
                ordinality_start: if *with_offset { 0 } else { 1 },
            })
        }
        _ => Err(sql_err(
            "only table references and subqueries are supported in FROM",
        )),
    }
}

/// Return names for a derived relation whose projection is explicit enough to
/// preserve its SQL relation qualifier through a later `JOIN ... USING`.
/// Scan-backed wildcard projections remain fail-closed because their catalog
/// schema is not available during SQL lowering.
fn plan_output_columns(plan: &LogicalPlan) -> Option<Vec<String>> {
    match plan {
        LogicalPlan::Unnest { columns, .. } => Some(columns.clone()),
        LogicalPlan::Project { input, columns } => {
            if columns.iter().any(|column| matches!(column, Expr::Star)) {
                return plan_output_columns(input);
            }
            columns
                .iter()
                .map(|column| match column {
                    Expr::Column(name) => Some(name.rsplit('.').next().unwrap_or(name).to_owned()),
                    Expr::Alias { name, .. } => Some(name.clone()),
                    _ => None,
                })
                .collect()
        }
        LogicalPlan::Filter { input, .. }
        | LogicalPlan::Sort { input, .. }
        | LogicalPlan::Limit { input, .. }
        | LogicalPlan::Offset { input, .. }
        | LogicalPlan::Distinct { input }
        | LogicalPlan::Window { input, .. } => plan_output_columns(input),
        _ => None,
    }
}

fn apply_joins(mut left: LogicalPlan, joins: &[ast::Join], ctes: &Lowering) -> Result<LogicalPlan> {
    for join in joins {
        let right = table_factor_to_plan(&join.relation, ctes, true)?;
        let left_qualifier = join_relation_qualifier(&left);
        let right_qualifier = join_relation_qualifier(&right);
        let (join_type, constraint) = match &join.join_operator {
            ast::JoinOperator::Inner(c) => (JoinType::Inner, Some(c)),
            ast::JoinOperator::LeftOuter(c) => (JoinType::Left, Some(c)),
            ast::JoinOperator::RightOuter(c) => (JoinType::Right, Some(c)),
            ast::JoinOperator::FullOuter(c) => (JoinType::Full, Some(c)),
            ast::JoinOperator::CrossJoin => (JoinType::Cross, None),
            other => return Err(sql_err(format!("unsupported join type: {other:?}"))),
        };
        let using_columns = match constraint {
            Some(ast::JoinConstraint::Using(columns)) => {
                Some(columns.iter().map(|column| column.value.clone()).collect())
            }
            _ => None,
        };
        let condition = match constraint {
            None | Some(ast::JoinConstraint::None) => None,
            Some(ast::JoinConstraint::On(expr)) => Some(ast_expr_to_expr(expr)?),
            Some(ast::JoinConstraint::Using(columns)) => {
                let left_qualifier = left_qualifier.ok_or_else(|| {
                    sql_err("JOIN USING requires a single base relation on the left")
                })?;
                let right_qualifier = right_qualifier.ok_or_else(|| {
                    sql_err("JOIN USING requires a single base relation on the right")
                })?;
                let predicates = columns
                    .iter()
                    .map(|column| {
                        let name = column.value.clone();
                        Expr::BinaryOp {
                            left: Box::new(Expr::Column(format!("{left_qualifier}.{name}"))),
                            op: BinaryOp::Eq,
                            right: Box::new(Expr::Column(format!("{right_qualifier}.{name}"))),
                        }
                    })
                    .collect::<Vec<_>>();
                predicates
                    .into_iter()
                    .reduce(|left, right| Expr::And(Box::new(left), Box::new(right)))
                    .ok_or_else(|| sql_err("JOIN USING requires at least one column"))
                    .map(Some)?
            }
            Some(other) => return Err(sql_err(format!("unsupported join constraint: {other:?}"))),
        };
        if join_type != JoinType::Cross && condition.is_none() {
            return Err(sql_err("non-cross joins require an ON condition"));
        }
        // The physical hash join requires equality keys. An inner join with a
        // residual predicate is still semantically well-defined: lower it to
        // a cross join followed by the original filter so the executor keeps
        // SQL's three-valued predicate semantics. Outer residual joins remain
        // rejected by the physical planner because null-extension requires a
        // dedicated residual-aware outer join implementation.
        if join_type == JoinType::Inner
            && condition
                .as_ref()
                .is_some_and(|expr| !is_equality_join_condition(expr))
        {
            let predicate = condition.expect("checked above");
            left = LogicalPlan::Join {
                left: Box::new(left),
                right: Box::new(right),
                join_type: JoinType::Cross,
                condition: None,
                assert_single_match: false,
                using_columns: using_columns.clone(),
                distribution: JoinDistribution::Partitioned,
            };
            left = LogicalPlan::Filter {
                input: Box::new(left),
                predicate,
            };
        } else {
            left = LogicalPlan::Join {
                left: Box::new(left),
                right: Box::new(right),
                join_type,
                condition,
                assert_single_match: false,
                using_columns,
                distribution: JoinDistribution::Partitioned,
            };
        }
    }
    Ok(left)
}

/// Return the qualifier used by a simple relation.  `USING` can be lowered
/// without catalog metadata when both sides are base relations; a composite
/// left side needs name resolution against its complete output schema and is
/// kept explicit until that binder exists.
fn join_relation_qualifier(plan: &LogicalPlan) -> Option<String> {
    match plan {
        LogicalPlan::Scan { table, alias, .. } => Some(
            alias
                .clone()
                .unwrap_or_else(|| table.rsplit('.').next().unwrap_or(table).to_owned()),
        ),
        LogicalPlan::Filter { input, .. } => join_relation_qualifier(input),
        LogicalPlan::Project { input, columns } => {
            if columns.len() == 1 && matches!(columns.first(), Some(Expr::Star)) {
                return join_relation_qualifier(input);
            }
            let mut qualifiers = columns.iter().filter_map(|column| match column {
                Expr::Alias { name, .. } => name.rsplit_once('.').map(|(qualifier, _)| qualifier),
                _ => None,
            });
            let qualifier = qualifiers.next()?.to_owned();
            qualifiers
                .all(|candidate| candidate == qualifier)
                .then_some(qualifier)
        }
        _ => None,
    }
}

fn is_equality_join_condition(expr: &Expr) -> bool {
    match expr {
        Expr::BinaryOp {
            left,
            op: kaveon_core::BinaryOp::Eq,
            right,
        } => matches!((&**left, &**right), (Expr::Column(_), Expr::Column(_))),
        Expr::And(left, right) => {
            is_equality_join_condition(left) && is_equality_join_condition(right)
        }
        _ => false,
    }
}

/// The names a SELECT list binds, in the order it binds them.
///
/// Only explicit aliases count. An unnamed expression has no name to be
/// referred to, and a column selected plainly already resolves as itself.
fn select_alias_names(projection: &[ast::SelectItem]) -> Vec<String> {
    projection
        .iter()
        .filter_map(|item| match item {
            ast::SelectItem::ExprWithAlias { alias, .. } => Some(alias.value.clone()),
            _ => None,
        })
        .collect()
}

/// Whether `expr` refers to `name` as a bare, unqualified identifier.
///
/// Qualified names are excluded deliberately: `t.total` names a column of `t`,
/// and a SELECT alias is not a member of any relation. Treating it as a
/// reference to the alias would reject a legitimate column whose table happens
/// to share the alias's name.
fn references_bare_identifier(expr: &ast::Expr, name: &str) -> bool {
    use ast::Expr as A;
    match expr {
        A::Identifier(ident) => ident.value.eq_ignore_ascii_case(name),
        A::BinaryOp { left, right, .. } => {
            references_bare_identifier(left, name) || references_bare_identifier(right, name)
        }
        A::UnaryOp { expr, .. } | A::Nested(expr) | A::Cast { expr, .. } => {
            references_bare_identifier(expr, name)
        }
        A::IsNull(expr)
        | A::IsNotNull(expr)
        | A::IsTrue(expr)
        | A::IsNotTrue(expr)
        | A::IsFalse(expr)
        | A::IsNotFalse(expr) => references_bare_identifier(expr, name),
        A::Between {
            expr, low, high, ..
        } => {
            references_bare_identifier(expr, name)
                || references_bare_identifier(low, name)
                || references_bare_identifier(high, name)
        }
        A::InList { expr, list, .. } => {
            references_bare_identifier(expr, name)
                || list
                    .iter()
                    .any(|item| references_bare_identifier(item, name))
        }
        A::Like { expr, pattern, .. } | A::ILike { expr, pattern, .. } => {
            references_bare_identifier(expr, name) || references_bare_identifier(pattern, name)
        }
        A::Function(function) => match &function.args {
            ast::FunctionArguments::List(list) => list.args.iter().any(|arg| match arg {
                ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(expr))
                | ast::FunctionArg::Named {
                    arg: ast::FunctionArgExpr::Expr(expr),
                    ..
                } => references_bare_identifier(expr, name),
                _ => false,
            }),
            _ => false,
        },
        A::Case {
            operand,
            conditions,
            results,
            else_result,
        } => {
            operand
                .as_ref()
                .is_some_and(|operand| references_bare_identifier(operand, name))
                || conditions
                    .iter()
                    .chain(results.iter())
                    .any(|expr| references_bare_identifier(expr, name))
                || else_result
                    .as_ref()
                    .is_some_and(|result| references_bare_identifier(result, name))
        }
        _ => false,
    }
}

/// Refuse a WHERE clause that refers to a name the SELECT list binds.
///
/// Without a schema the planner cannot tell this apart from a real column of
/// the same name, so it cannot resolve it -- and it previously did not try,
/// letting the reference reach storage and surface as a missing column in a
/// Parquet file. The alias is in the query the person wrote, so the refusal
/// says so, and names the rewrite that works.
fn reject_select_alias_in_where(select: &ast::Select, expr: &ast::Expr) -> Result<()> {
    for alias in select_alias_names(&select.projection) {
        if references_bare_identifier(expr, &alias) {
            return Err(sql_err(format!(
                "WHERE cannot refer to the SELECT alias '{alias}'; a filter is applied before \
the SELECT list is computed. Repeat the expression in WHERE, or wrap the query and filter \
outside it"
            )));
        }
    }
    Ok(())
}

fn build_where(plan: LogicalPlan, select: &ast::Select, ctes: &Lowering) -> Result<LogicalPlan> {
    match &select.selection {
        None => Ok(plan),
        Some(expr) => {
            reject_select_alias_in_where(select, expr)?;
            let mut plan = plan;
            let mut remaining = Vec::new();
            extract_subquery_predicates(expr, &mut plan, &mut remaining, ctes)?;
            if remaining.is_empty() {
                Ok(plan)
            } else {
                let mut predicate = remaining
                    .into_iter()
                    .reduce(|a, b| Expr::And(Box::new(a), Box::new(b)))
                    .unwrap();
                bind_opaque_operations(&plan, &mut predicate)?;
                Ok(LogicalPlan::Filter {
                    input: Box::new(plan),
                    predicate,
                })
            }
        }
    }
}

fn extract_subquery_predicates(
    expr: &ast::Expr,
    plan: &mut LogicalPlan,
    remaining: &mut Vec<Expr>,
    ctes: &Lowering,
) -> Result<()> {
    match expr {
        ast::Expr::BinaryOp {
            left,
            op: ast::BinaryOperator::And,
            right,
        } => {
            extract_subquery_predicates(left, plan, remaining, ctes)?;
            extract_subquery_predicates(right, plan, remaining, ctes)?;
            Ok(())
        }
        ast::Expr::InSubquery {
            expr: lhs,
            subquery,
            negated,
        } => {
            let left_key = ast_expr_to_expr(lhs)?;
            let sub_plan = query_to_plan(subquery, ctes)?;
            ctes.check_subquery(&sub_plan)?;
            // The physical operator binds the sole projected output by position.
            let right_key = Expr::Column("*".into());
            let current = std::mem::replace(
                plan,
                LogicalPlan::Scan {
                    table: String::new(),
                    alias: None,
                    columns: None,
                },
            );
            if *negated {
                *plan = LogicalPlan::AntiJoin {
                    left: Box::new(current),
                    right: Box::new(sub_plan),
                    left_key,
                    right_key,
                    residual: None,
                    null_aware: true,
                };
            } else {
                *plan = LogicalPlan::SemiJoin {
                    left: Box::new(current),
                    right: Box::new(sub_plan),
                    left_key,
                    right_key,
                    residual: None,
                };
            }
            Ok(())
        }
        ast::Expr::Exists { subquery, negated } => {
            let sub_plan = query_to_plan(subquery, ctes)?;
            ctes.check_subquery(&sub_plan)?;
            // Existence depends on row cardinality, including NULL-valued
            // rows. A literal key marks the subquery as uncorrelated as
            // lowered; the binder replaces it with the correlation's key.
            let right_key = Expr::Literal(ScalarValue::Int64(1));
            let left_key = right_key.clone();
            let current = std::mem::replace(
                plan,
                LogicalPlan::Scan {
                    table: String::new(),
                    alias: None,
                    columns: None,
                },
            );
            if *negated {
                *plan = LogicalPlan::AntiJoin {
                    left: Box::new(current),
                    right: Box::new(sub_plan),
                    left_key,
                    right_key,
                    residual: None,
                    null_aware: false,
                };
            } else {
                *plan = LogicalPlan::SemiJoin {
                    left: Box::new(current),
                    right: Box::new(sub_plan),
                    left_key,
                    right_key,
                    residual: None,
                };
            }
            Ok(())
        }
        ast::Expr::Nested(inner) => extract_subquery_predicates(inner, plan, remaining, ctes),
        other => {
            let rewritten = replace_scalar_subqueries(other, ctes, &mut |scalar| {
                let current = std::mem::replace(
                    plan,
                    LogicalPlan::Scan {
                        table: String::new(),
                        alias: None,
                        columns: None,
                    },
                );
                *plan = LogicalPlan::Join {
                    left: Box::new(current),
                    right: Box::new(scalar),
                    join_type: JoinType::Left,
                    condition: Some(Expr::Literal(ScalarValue::Bool(true))),
                    assert_single_match: true,
                    using_columns: None,
                    distribution: JoinDistribution::Partitioned,
                };
            })?;
            remaining.push(ast_expr_to_expr(&rewritten)?);
            Ok(())
        }
    }
}

/// Each scalar subquery in `expr` becomes one column of a single-row
/// relation, handed to `sink` to join into the query, and the expression
/// refers to that column. `x < (SELECT avg(y) FROM t)` is `x <
/// __kaveon_scalar_0` beside a null-preserving join with the scalar relation; the
/// binder later turns a subquery correlated with the query into a join on
/// the correlation. Only subqueries in comparison positions are lowered;
/// one nested deeper keeps its error.
fn replace_scalar_subqueries(
    expr: &ast::Expr,
    ctes: &Lowering,
    sink: &mut dyn FnMut(LogicalPlan),
) -> Result<ast::Expr> {
    Ok(match expr {
        ast::Expr::Subquery(query) => {
            let name = ctes.scalar_name();
            let plan = query_to_plan(query, ctes)?;
            ctes.check_subquery(&plan)?;
            sink(scalar_subquery_plan(plan, &name)?);
            ast::Expr::Identifier(ast::Ident::new(name))
        }
        ast::Expr::BinaryOp { left, op, right } => ast::Expr::BinaryOp {
            left: Box::new(replace_scalar_subqueries(left, ctes, sink)?),
            op: op.clone(),
            right: Box::new(replace_scalar_subqueries(right, ctes, sink)?),
        },
        ast::Expr::Nested(inner) => {
            ast::Expr::Nested(Box::new(replace_scalar_subqueries(inner, ctes, sink)?))
        }
        ast::Expr::UnaryOp { op, expr } => ast::Expr::UnaryOp {
            op: *op,
            expr: Box::new(replace_scalar_subqueries(expr, ctes, sink)?),
        },
        ast::Expr::Between {
            expr,
            negated,
            low,
            high,
        } => ast::Expr::Between {
            expr: Box::new(replace_scalar_subqueries(expr, ctes, sink)?),
            negated: *negated,
            low: Box::new(replace_scalar_subqueries(low, ctes, sink)?),
            high: Box::new(replace_scalar_subqueries(high, ctes, sink)?),
        },
        // Scalar subqueries are valid operands of scalar functions in Trino,
        // for example COALESCE((SELECT max(v) FROM t), 0).  Lower every
        // expression argument before the function reaches the ordinary
        // expression binder; the existing single-row relation join then
        // supplies the named scalar column to the function evaluator.
        ast::Expr::Function(function) => {
            let mut function = function.clone();
            if let ast::FunctionArguments::List(list) = &mut function.args {
                for argument in &mut list.args {
                    if let ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(argument)) =
                        argument
                    {
                        *argument = replace_scalar_subqueries(argument, ctes, sink)?;
                    }
                }
            }
            ast::Expr::Function(function)
        }
        ast::Expr::Case {
            operand,
            conditions,
            results,
            else_result,
        } => ast::Expr::Case {
            operand: operand
                .as_ref()
                .map(|operand| replace_scalar_subqueries(operand, ctes, sink))
                .transpose()?
                .map(Box::new),
            conditions: conditions
                .iter()
                .map(|condition| replace_scalar_subqueries(condition, ctes, sink))
                .collect::<Result<Vec<_>>>()?,
            results: results
                .iter()
                .map(|result| replace_scalar_subqueries(result, ctes, sink))
                .collect::<Result<Vec<_>>>()?,
            else_result: else_result
                .as_ref()
                .map(|result| replace_scalar_subqueries(result, ctes, sink))
                .transpose()?
                .map(Box::new),
        },
        other => other.clone(),
    })
}

/// Whether this relation can produce at most one row without inspecting data.
/// Scalar lowering uses this proof to admit safe LIMIT > 1 shapes (for
/// example, LIMIT 2 over a global aggregate) without accepting a relation
/// that may duplicate its outer row.
fn scalar_relation_at_most_one(plan: &LogicalPlan) -> bool {
    match plan {
        LogicalPlan::Aggregate { group_by, .. } => group_by.is_empty(),
        // These operators can filter or reshape rows, but cannot increase the
        // input cardinality. In particular, HAVING may remove the global
        // aggregate row, so the scalar attachment must preserve NULL-fill.
        LogicalPlan::Filter { input, .. }
        | LogicalPlan::Project { input, .. }
        | LogicalPlan::Distinct { input }
        | LogicalPlan::Sort { input, .. }
        | LogicalPlan::Offset { input, .. } => scalar_relation_at_most_one(input),
        LogicalPlan::Limit { input, count } => *count <= 1 || scalar_relation_at_most_one(input),
        // Constant ARRAY UNNEST has no more rows than its literal arguments.
        LogicalPlan::Unnest { expressions, .. } => expressions.iter().all(|expr| {
            matches!(
                expr,
                Expr::Function { name, args } if name == "ARRAY" && args.len() <= 1
            )
        }),
        _ => false,
    }
}

/// The subquery's plan as a relation with its value exposed as `name`. The
/// enclosing scalar join supplies NULL when this relation is empty and checks
/// cardinality at execution time.
fn scalar_subquery_plan(plan: LogicalPlan, name: &str) -> Result<LogicalPlan> {
    if let LogicalPlan::Limit { input, count } = &plan
        && *count > 0
        && let LogicalPlan::Offset {
            input: offset_input,
            count: offset_count,
        } = input.as_ref()
        && let LogicalPlan::Sort {
            input: sorted_input,
            order_by,
        } = offset_input.as_ref()
        && let LogicalPlan::Project {
            input: projected_input,
            columns,
        } = sorted_input.as_ref()
    {
        let [column] = columns.as_slice() else {
            return Err(sql_err("a scalar subquery must select exactly one column"));
        };
        if matches!(column, Expr::Star) {
            return Err(sql_err("a scalar subquery must select exactly one column"));
        }
        let aliased = LogicalPlan::Project {
            input: projected_input.clone(),
            columns: vec![
                column.clone(),
                Expr::Alias {
                    expr: Box::new(column.clone()),
                    name: name.to_owned(),
                },
            ],
        };
        let sorted = LogicalPlan::Sort {
            input: Box::new(aliased),
            order_by: order_by.clone(),
        };
        let bounded = LogicalPlan::Limit {
            input: Box::new(LogicalPlan::Offset {
                input: Box::new(sorted),
                count: *offset_count,
            }),
            count: *count,
        };
        return Ok(LogicalPlan::Project {
            input: Box::new(bounded),
            columns: vec![Expr::Alias {
                expr: Box::new(Expr::Column(name.to_owned())),
                name: name.to_owned(),
            }],
        });
    }
    if let LogicalPlan::Limit { input, count } = &plan
        && *count > 0
        && let LogicalPlan::Sort {
            input: sorted_input,
            order_by,
        } = input.as_ref()
        && let LogicalPlan::Project {
            input: projected_input,
            columns,
        } = sorted_input.as_ref()
    {
        let [column] = columns.as_slice() else {
            return Err(sql_err("a scalar subquery must select exactly one column"));
        };
        if matches!(column, Expr::Star) {
            return Err(sql_err("a scalar subquery must select exactly one column"));
        }
        let aliased = LogicalPlan::Project {
            input: projected_input.clone(),
            columns: vec![
                column.clone(),
                Expr::Alias {
                    expr: Box::new(column.clone()),
                    name: name.to_owned(),
                },
            ],
        };
        let sorted = LogicalPlan::Sort {
            input: Box::new(aliased),
            order_by: order_by.clone(),
        };
        return Ok(LogicalPlan::Project {
            input: Box::new(LogicalPlan::Limit {
                input: Box::new(sorted),
                count: *count,
            }),
            columns: vec![Expr::Alias {
                expr: Box::new(Expr::Column(name.to_owned())),
                name: name.to_owned(),
            }],
        });
    }
    // A bounded scalar relation may carry an OFFSET below its positive LIMIT.
    // Keep the bound (and any ordering) while aliasing the source expression;
    // without this case the planner rejects the otherwise safe
    // `SELECT value FROM t OFFSET n LIMIT 1` shape because the Offset node is
    // hidden beneath the scalar's top-level Limit.
    if let LogicalPlan::Limit { input, count } = &plan
        && *count > 0
        && let LogicalPlan::Offset {
            input: offset_input,
            count: offset_count,
        } = input.as_ref()
        && let LogicalPlan::Project {
            input: projected_input,
            columns,
        } = offset_input.as_ref()
    {
        let [column] = columns.as_slice() else {
            return Err(sql_err("a scalar subquery must select exactly one column"));
        };
        if matches!(column, Expr::Star) {
            return Err(sql_err("a scalar subquery must select exactly one column"));
        }
        let source = LogicalPlan::Project {
            input: projected_input.clone(),
            columns: vec![
                column.clone(),
                Expr::Alias {
                    expr: Box::new(column.clone()),
                    name: name.to_owned(),
                },
            ],
        };
        let bounded = LogicalPlan::Limit {
            input: Box::new(LogicalPlan::Offset {
                input: Box::new(source),
                count: *offset_count,
            }),
            count: *count,
        };
        return Ok(LogicalPlan::Project {
            input: Box::new(bounded),
            columns: vec![Expr::Alias {
                expr: Box::new(Expr::Column(name.to_owned())),
                name: name.to_owned(),
            }],
        });
    }
    // An ungrouped aggregate is already a one-row relation. A positive
    // top-level LIMIT cannot change that scalar value, so remove it before
    // validating the scalar shape. LIMIT 0 is retained: an empty scalar
    // requires null-fill/Apply semantics that this lowering does not provide.
    let (plan, positive_limit, zero_limit, positive_offset) = match plan {
        LogicalPlan::Limit { input, count } if count > 0 => {
            (LogicalPlan::Limit { input, count }, true, false, false)
        }
        LogicalPlan::Limit { input, count: 0 } => (*input, false, true, false),
        LogicalPlan::Offset { input, count } if count > 0 => (*input, false, false, true),
        plan => (plan, false, false, false),
    };
    let (bounded_limit, input, columns) = match plan {
        LogicalPlan::Limit { input, count } if positive_limit => {
            let LogicalPlan::Project { input, columns } = *input else {
                return Err(sql_err("a scalar subquery must select exactly one column"));
            };
            (Some(count), input, columns)
        }
        LogicalPlan::Project { input, columns } if matches!(input.as_ref(), LogicalPlan::Limit { count, .. } if *count > 0) =>
        {
            let count = match input.as_ref() {
                LogicalPlan::Limit { count, .. } => *count,
                _ => unreachable!(),
            };
            (Some(count), input, columns)
        }
        LogicalPlan::Project { input, columns } => (None, input, columns),
        _ => return Err(sql_err("a scalar subquery must select exactly one column")),
    };
    let [column] = columns.as_slice() else {
        return Err(sql_err("a scalar subquery must select exactly one column"));
    };
    if matches!(column, Expr::Star) {
        return Err(sql_err("a scalar subquery must select exactly one column"));
    }
    if zero_limit || (positive_offset && scalar_relation_at_most_one(&input)) {
        return Ok(LogicalPlan::Unnest {
            expressions: vec![Expr::Function {
                name: "ARRAY".to_owned(),
                args: vec![Expr::Literal(ScalarValue::Null)],
            }],
            columns: vec![name.to_owned()],
            with_ordinality: false,
            ordinality_column: "ordinality".to_owned(),
            ordinality_start: 1,
        });
    }
    if positive_offset {
        return Err(sql_err(
            "a positive scalar OFFSET requires an ungrouped aggregate or a constant single row",
        ));
    }
    if let Some(count) = bounded_limit
        && !scalar_relation_at_most_one(&input)
    {
        let source = LogicalPlan::Project {
            input,
            columns: vec![Expr::Alias {
                expr: Box::new(column.clone()),
                name: name.to_owned(),
            }],
        };
        return Ok(LogicalPlan::Project {
            input: Box::new(LogicalPlan::Limit {
                input: Box::new(source),
                count,
            }),
            columns: vec![Expr::Alias {
                expr: Box::new(Expr::Column(name.to_owned())),
                name: name.to_owned(),
            }],
        });
    }
    let expr = match column {
        Expr::Alias { expr, .. } => (**expr).clone(),
        other => other.clone(),
    };
    Ok(LogicalPlan::Project {
        input,
        columns: vec![Expr::Alias {
            expr: Box::new(expr),
            name: name.to_owned(),
        }],
    })
}

fn build_aggregate(
    plan: LogicalPlan,
    select: &ast::Select,
    approximate: bool,
) -> Result<LogicalPlan> {
    const MAX_GROUPING_SET_BRANCHES: usize = 4096;
    let (group_by_ast, grouping_sets_ast) = match &select.group_by {
        ast::GroupByExpr::Expressions(exprs, modifiers) => {
            // The SQL Server spelling `GROUP BY a, b WITH ROLLUP` (and the
            // equivalent ClickHouse `WITH CUBE`) has the same finite grouping
            // set semantics as the explicit `ROLLUP(a, b)` / `CUBE(a, b)`
            // forms handled below.  Lower only a single modifier applied to
            // ordinary expressions; combinations with an explicit grouping
            // expression are ambiguous and remain fail-closed. `WITH TOTALS`
            // has different ClickHouse output semantics and is not implied by
            // SQL Server ROLLUP/CUBE, so it remains unsupported.
            let mut group_by_ast = exprs.clone();
            if !modifiers.is_empty() {
                if modifiers.len() != 1
                    || exprs.iter().any(|expr| {
                        matches!(
                            expr,
                            ast::Expr::GroupingSets(_) | ast::Expr::Cube(_) | ast::Expr::Rollup(_)
                        )
                    })
                {
                    return Err(sql_err(
                        "GROUP BY modifiers require ordinary expressions and one WITH ROLLUP or WITH CUBE",
                    ));
                }
                group_by_ast = match modifiers[0] {
                    ast::GroupByWithModifier::Rollup => vec![ast::Expr::Rollup(
                        exprs.iter().cloned().map(|expr| vec![expr]).collect(),
                    )],
                    ast::GroupByWithModifier::Cube => vec![ast::Expr::Cube(
                        exprs.iter().cloned().map(|expr| vec![expr]).collect(),
                    )],
                    ast::GroupByWithModifier::Totals => {
                        return Err(sql_err(
                            "GROUP BY WITH TOTALS is not supported; use GROUPING SETS or ROLLUP",
                        ));
                    }
                };
            }
            let sets = group_by_ast.iter().find_map(|expr| match expr {
                ast::Expr::GroupingSets(sets) => Some(sets.clone()),
                ast::Expr::Cube(keys) => {
                    // CUBE is a finite expansion of every subset. Keep an
                    // explicit bound so malformed/generated SQL cannot
                    // allocate an exponential plan without a clear error.
                    let keys = keys.iter().flatten().cloned().collect::<Vec<_>>();
                    if keys.len() >= 16 {
                        return Some(Vec::new());
                    }
                    let mut sets = Vec::with_capacity(1usize << keys.len());
                    for mask in 0..(1usize << keys.len()) {
                        sets.push(
                            keys.iter()
                                .enumerate()
                                .filter(|(index, _)| mask & (1usize << *index) != 0)
                                .map(|(_, key)| key.clone())
                                .collect(),
                        );
                    }
                    Some(sets)
                }
                ast::Expr::Rollup(keys) => {
                    let keys = keys.iter().flatten().cloned().collect::<Vec<_>>();
                    let mut sets = Vec::with_capacity(keys.len() + 1);
                    for length in (0..=keys.len()).rev() {
                        sets.push(keys.iter().take(length).cloned().collect());
                    }
                    Some(sets)
                }
                _ => None,
            });
            (group_by_ast, sets)
        }
        ast::GroupByExpr::All(modifiers) => {
            if !modifiers.is_empty() {
                return Err(sql_err(
                    "GROUP BY ALL does not support ROLLUP, CUBE, or other grouping modifiers",
                ));
            }
            let mut keys = Vec::new();
            let mut aliases = std::collections::HashSet::new();
            let mut found_aggregate = false;
            for item in &select.projection {
                let (expr, alias) = match item {
                    ast::SelectItem::UnnamedExpr(expr) => (expr, None),
                    ast::SelectItem::ExprWithAlias { expr, alias } => (expr, Some(alias)),
                    ast::SelectItem::Wildcard(_) | ast::SelectItem::QualifiedWildcard(_, _) => {
                        return Err(sql_err(
                            "GROUP BY ALL requires an explicit, non-wildcard select list",
                        ));
                    }
                };
                if let Some(alias) = alias
                    && !aliases.insert(alias.value.to_lowercase())
                {
                    return Err(sql_err("GROUP BY ALL requires unique select-list aliases"));
                }
                match expr {
                    ast::Expr::Identifier(_) | ast::Expr::CompoundIdentifier(_) => {
                        keys.push(expr.clone());
                    }
                    ast::Expr::Function(function)
                        if function.over.is_none()
                            && is_aggregate_function(&canonical_function_name(function)) =>
                    {
                        found_aggregate = true;
                    }
                    _ => {
                        return Err(sql_err(
                            "GROUP BY ALL currently supports column projections and direct aggregate calls",
                        ));
                    }
                }
            }
            if keys.is_empty() && !found_aggregate {
                return Err(sql_err(
                    "GROUP BY ALL requires a projected column or aggregate",
                ));
            }
            (keys, None)
        }
    };
    let group_by: Vec<Expr> = if grouping_sets_ast.is_some() {
        Vec::new()
    } else {
        group_by_ast
            .iter()
            .map(ast_expr_to_expr)
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            // A literal contributes the same value to every input row.  Keeping
            // it as a hash key needlessly widens every partial group and exchange
            // frame (ClickBench q35 uses `GROUP BY 1, URL`).  The projection
            // above the aggregate still evaluates the literal for each output
            // row, so SQL results and column order are unchanged.
            .filter(|expr| !matches!(expr, Expr::Literal(_)))
            .collect()
    };

    let mut aggregates = Vec::new();
    for item in &select.projection {
        collect_aggregates_from_select_item(item, &mut aggregates)?;
    }
    // HAVING may aggregate what the projection does not (`SELECT k ...
    // GROUP BY k HAVING SUM(x) > 300`); an aggregate it shares with the
    // projection is computed once.
    if let Some(having) = &select.having {
        let mut from_having = Vec::new();
        collect_aggregates_from_ast_expr(having, &mut from_having)?;
        for aggregate in from_having {
            if !aggregates.contains(&aggregate) {
                aggregates.push(aggregate);
            }
        }
    }
    for aggregate in &aggregates {
        if let AggregateExpr::MergeHll(arg) = aggregate
            && !sketch_expression(&plan, arg)
        {
            return Err(KaveonError::FunctionNotFound(
                "MERGE requires a HyperLogLog".into(),
            ));
        }
    }
    if approximate {
        aggregates = aggregates
            .into_iter()
            .map(AggregateExpr::approximated)
            .collect();
    }

    // Lower the basic Trino `GROUPING SETS ((a), (b), …)` form into
    // equivalent aggregate branches. Each branch keeps the same typed output
    // columns: keys absent from a set are represented by a CASE expression
    // whose column arm preserves the source type and whose value is NULL.
    // Grouping metadata functions remain separate because they need a
    // grouping-id column in addition to these expanded aggregate branches.
    if let Some(sets_ast) = grouping_sets_ast {
        if sets_ast.is_empty() {
            return Err(sql_err(
                "GROUP BY CUBE with 16 or more keys is not supported",
            ));
        }
        if sets_ast.len() > MAX_GROUPING_SET_BRANCHES {
            return Err(sql_err(format!(
                "GROUPING SETS expands to too many branches (maximum {MAX_GROUPING_SET_BRANCHES})"
            )));
        }
        if aggregates.is_empty() {
            return Err(sql_err("GROUPING SETS requires at least one aggregate"));
        }
        let ordinary_group_by = group_by_ast
            .iter()
            .filter(|expression| {
                !matches!(
                    expression,
                    ast::Expr::GroupingSets(_) | ast::Expr::Cube(_) | ast::Expr::Rollup(_)
                )
            })
            .map(ast_expr_to_expr)
            .collect::<Result<Vec<_>>>()?;
        let mut full_group_by = Vec::new();
        // Ordinary keys beside a grouping specification are present in every
        // expanded branch (for example, `GROUP BY region, CUBE (platform)`).
        // Keep them first so the visible output order follows the query.
        for expression in ordinary_group_by {
            if !matches!(expression, Expr::Column(_)) {
                return Err(sql_err(
                    "GROUPING SETS currently requires column grouping keys",
                ));
            }
            if !full_group_by.contains(&expression) {
                full_group_by.push(expression);
            }
        }
        let ordinary_count = full_group_by.len();
        for set in &sets_ast {
            for expression in set {
                let expression = ast_expr_to_expr(expression)?;
                if !matches!(expression, Expr::Column(_)) {
                    return Err(sql_err(
                        "GROUPING SETS currently requires column grouping keys",
                    ));
                }
                if !full_group_by.contains(&expression) {
                    full_group_by.push(expression);
                }
            }
        }
        let mut grouping_columns = Vec::new();
        for item in &select.projection {
            if let ast::SelectItem::UnnamedExpr(expr)
            | ast::SelectItem::ExprWithAlias { expr, .. } = item
            {
                collect_grouping_columns_from_ast_expr(expr, &mut grouping_columns)?;
            }
        }
        if let Some(having) = &select.having {
            collect_grouping_columns_from_ast_expr(having, &mut grouping_columns)?;
        }
        for column in &grouping_columns {
            if !full_group_by.contains(&Expr::Column(column.clone())) {
                return Err(sql_err(format!(
                    "GROUPING column '{column}' is not present in the grouping keys"
                )));
            }
        }
        let mut inputs = Vec::with_capacity(sets_ast.len());
        for set in sets_ast {
            let mut set = set
                .iter()
                .map(ast_expr_to_expr)
                .collect::<Result<Vec<_>>>()?;
            // Ordinary keys are the prefix of full_group_by and are present
            // in every branch; set-specific keys are not.
            for expression in &full_group_by[..ordinary_count] {
                if !set.contains(expression) {
                    set.push(expression.clone());
                }
            }
            let mut group_by: Vec<Expr> = full_group_by
                .iter()
                .map(|expression| {
                    let Expr::Column(name) = expression else {
                        unreachable!("validated grouping key")
                    };
                    let expression = if set.contains(expression) {
                        Expr::Column(name.clone())
                    } else {
                        Expr::Case {
                            operand: None,
                            when_then: vec![(
                                Expr::Literal(ScalarValue::Bool(false)),
                                Expr::Column(name.clone()),
                            )],
                            else_expr: Some(Box::new(Expr::Literal(ScalarValue::Null))),
                        }
                    };
                    Expr::Alias {
                        expr: Box::new(expression),
                        name: name.clone(),
                    }
                })
                .collect();
            for column in &grouping_columns {
                let flag = if set.contains(&Expr::Column(column.clone())) {
                    0
                } else {
                    1
                };
                group_by.push(Expr::Alias {
                    // Trino's GROUPING() metadata is INTEGER. Keep its
                    // synthesized branch marker at that width instead of
                    // inheriting the engine's default BIGINT literal type.
                    expr: Box::new(Expr::Cast {
                        expr: Box::new(Expr::Literal(ScalarValue::Int64(flag))),
                        data_type: CastTarget::Int32,
                    }),
                    name: grouping_marker_name(column),
                });
            }
            inputs.push(LogicalPlan::Aggregate {
                input: Box::new(plan.clone()),
                group_by,
                aggregates: aggregates.clone(),
            });
        }
        return Ok(LogicalPlan::Union { inputs, all: true });
    }

    // GROUP BY over plain columns with nothing to aggregate is DISTINCT over
    // those columns.
    if aggregates.is_empty()
        && !group_by.is_empty()
        && group_by.iter().all(|expr| matches!(expr, Expr::Column(_)))
    {
        return Ok(LogicalPlan::Distinct {
            input: Box::new(LogicalPlan::Project {
                input: Box::new(plan),
                columns: group_by,
            }),
        });
    }

    // COUNT(DISTINCT x) [GROUP BY k] is COUNT(x) over the distinct (k, x)
    // rows: the distinct step partitions across the workers by value, so no
    // single task has to hold every distinct value.
    if let [
        AggregateExpr::Count {
            expr: Expr::Column(column),
            distinct: true,
        },
    ] = aggregates.as_slice()
        && group_by.iter().all(|expr| matches!(expr, Expr::Column(_)))
    {
        let counted = Expr::Column(column.clone());
        let mut columns = group_by.clone();
        if !columns.contains(&counted) {
            columns.push(counted.clone());
        }
        return Ok(LogicalPlan::Aggregate {
            input: Box::new(LogicalPlan::Distinct {
                input: Box::new(LogicalPlan::Project {
                    input: Box::new(plan),
                    columns,
                }),
            }),
            group_by,
            aggregates: vec![AggregateExpr::Count {
                expr: counted,
                distinct: false,
            }],
        });
    }

    // STRING_AGG(DISTINCT value, separator) is lowered through a distinct
    // projection before the mergeable aggregate.  Keeping the group keys in
    // that projection makes the rewrite exact for grouped and ungrouped
    // queries alike, including distributed partial/final aggregation.  The
    // aggregate itself therefore remains the existing bounded STRING_AGG
    // state, with no worker-local deduplication that could miss duplicates
    // crossing an exchange boundary.
    if let [
        AggregateExpr::StringAgg {
            expr: Expr::Column(column),
            distinct: true,
            ..
        },
    ] = aggregates.as_slice()
        && group_by.iter().all(|expr| matches!(expr, Expr::Column(_)))
    {
        let counted = Expr::Column(column.clone());
        let mut columns = group_by.clone();
        let already_projected = columns.iter().any(|expression| {
            matches!(expression, Expr::Column(name) if name.rsplit('.').next() == Some(column))
        });
        if !already_projected {
            columns.push(counted);
        }
        let mut aggregate = aggregates[0].clone();
        if let AggregateExpr::StringAgg { distinct, .. } = &mut aggregate {
            *distinct = false;
        }
        return Ok(LogicalPlan::Aggregate {
            input: Box::new(LogicalPlan::Distinct {
                input: Box::new(LogicalPlan::Project {
                    input: Box::new(plan),
                    columns,
                }),
            }),
            group_by,
            aggregates: vec![aggregate],
        });
    }

    if aggregates
        .iter()
        .any(|aggregate| matches!(aggregate, AggregateExpr::StringAgg { distinct: true, .. }))
    {
        return Err(sql_err(
            "DISTINCT STRING_AGG requires one column value aggregate and ordinary column grouping",
        ));
    }

    Ok(LogicalPlan::Aggregate {
        input: Box::new(plan),
        group_by,
        aggregates,
    })
}

/// The HAVING filter, and the single-row relations of its scalar
/// subqueries, which join the aggregate's output once the aggregate is
/// lowered (see `attach_having_scalars`).
fn build_having(
    plan: LogicalPlan,
    select: &ast::Select,
    ctes: &Lowering,
) -> Result<(LogicalPlan, Vec<LogicalPlan>)> {
    match &select.having {
        None => Ok((plan, Vec::new())),
        Some(expr) => {
            let mut scalars = Vec::new();
            let rewritten =
                replace_scalar_subqueries(expr, ctes, &mut |scalar| scalars.push(scalar))?;
            let predicate = ast_expr_to_expr(&rewritten)?;
            Ok((
                LogicalPlan::Filter {
                    input: Box::new(plan),
                    predicate,
                },
                scalars,
            ))
        }
    }
}

/// Trino does not resolve SELECT-list aliases in HAVING. Reject a reference to
/// an aggregate alias during analysis so it keeps the standard
/// COLUMN_NOT_FOUND identity instead of failing later as an internal bind or
/// execution error.
fn reject_having_aggregate_alias(select: &ast::Select) -> Result<()> {
    let Some(having) = &select.having else {
        return Ok(());
    };
    let aggregate_aliases = select
        .projection
        .iter()
        .filter_map(|item| match item {
            ast::SelectItem::ExprWithAlias { expr, alias } if contains_aggregate_expr(expr) => {
                Some(alias.value.to_ascii_lowercase())
            }
            _ => None,
        })
        .collect::<std::collections::HashSet<_>>();
    if aggregate_aliases.is_empty() {
        return Ok(());
    }

    let mut expression = having.clone();
    let mut missing = None;
    let _ = visit_expressions_mut(&mut expression, &mut |node: &mut ast::Expr| {
        let ast::Expr::Identifier(identifier) = node else {
            return ControlFlow::<()>::Continue(());
        };
        if aggregate_aliases.contains(&identifier.value.to_ascii_lowercase()) {
            missing = Some(identifier.value.clone());
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    });
    match missing {
        Some(name) => Err(KaveonError::ColumnNotFound(name)),
        None => Ok(()),
    }
}

type ExpressionBindings = Vec<(Expr, Expr)>;

/// Keep the SQL quantifier in references until binding selects the accumulator.
fn distinct_call(call: Expr) -> Expr {
    Expr::Function {
        name: "DISTINCT".into(),
        args: vec![call],
    }
}

/// Compute aggregate/group expressions once below aggregation, then bind
/// references above it to the resulting columns. Both execution paths receive
/// column-only aggregate arguments while preserving the original SQL types.
fn lower_aggregate_expressions(
    plan: LogicalPlan,
    force: bool,
) -> Result<(LogicalPlan, ExpressionBindings)> {
    match plan {
        LogicalPlan::Project { input, columns } => {
            let (input, bindings) = lower_aggregate_expressions(*input, force)?;
            let columns = columns
                .into_iter()
                .map(|e| replace_bound_expression(e, &bindings))
                .collect();
            Ok((
                LogicalPlan::Project {
                    input: Box::new(input),
                    columns,
                },
                bindings,
            ))
        }
        LogicalPlan::Filter { input, predicate } => {
            let (input, bindings) = lower_aggregate_expressions(*input, force)?;
            let predicate = replace_bound_expression(predicate, &bindings);
            Ok((
                LogicalPlan::Filter {
                    input: Box::new(input),
                    predicate,
                },
                bindings,
            ))
        }
        LogicalPlan::Distinct { input } => {
            let (input, bindings) = lower_aggregate_expressions(*input, force)?;
            Ok((
                LogicalPlan::Distinct {
                    input: Box::new(input),
                },
                bindings,
            ))
        }
        LogicalPlan::Window {
            input,
            window_exprs,
        } => {
            let (input, bindings) = lower_aggregate_expressions(*input, force)?;
            let window_exprs = window_exprs
                .into_iter()
                .map(|e| replace_bound_expression(e, &bindings))
                .collect();
            Ok((
                LogicalPlan::Window {
                    input: Box::new(input),
                    window_exprs,
                },
                bindings,
            ))
        }
        LogicalPlan::Union { inputs, all } => {
            let mut lowered = Vec::with_capacity(inputs.len());
            let mut bindings = Vec::new();
            for input in inputs {
                let (input, input_bindings) = lower_aggregate_expressions(input, force)?;
                if bindings.is_empty() {
                    bindings = input_bindings;
                }
                lowered.push(input);
            }
            Ok((
                LogicalPlan::Union {
                    inputs: lowered,
                    all,
                },
                bindings,
            ))
        }
        LogicalPlan::Aggregate {
            input,
            mut group_by,
            mut aggregates,
        } => {
            let mut output_groups: HashMap<String, Vec<usize>> = HashMap::new();
            for (index, aggregate) in aggregates.iter().enumerate() {
                output_groups
                    .entry(aggregate.output_name())
                    .or_default()
                    .push(index);
            }
            for (base_name, indexes) in output_groups {
                let has_distinct_calls = indexes.iter().enumerate().any(|(offset, index)| {
                    indexes[offset + 1..]
                        .iter()
                        .any(|other| aggregates[*index] != aggregates[*other])
                });
                if has_distinct_calls
                    && indexes
                        .iter()
                        .all(|index| matches!(aggregates[*index], AggregateExpr::ArrayAgg { .. }))
                {
                    for index in indexes {
                        if let AggregateExpr::ArrayAgg { output_alias, .. } = &mut aggregates[index]
                        {
                            *output_alias = Some(format!("__kaveon_aggregate_{index}_{base_name}"));
                        }
                    }
                }
            }
            let complex = group_by.iter().any(|e| !matches!(e, Expr::Column(_)))
                || aggregates.iter().any(|a| {
                    !matches!(a.argument(), Expr::Column(_) | Expr::Star)
                        || matches!(
                            a,
                            AggregateExpr::ArrayAgg {
                                filter: Some(_),
                                ..
                            }
                        )
                });
            let mut output_names = std::collections::HashMap::new();
            let colliding = aggregates.len() > 1
                && aggregates.iter().any(|aggregate| {
                    output_names
                        .insert(aggregate.output_name(), aggregate)
                        .is_some_and(|previous| previous != aggregate)
                });
            // The single-column DISTINCT rewrite may already have moved the
            // deduplication below COUNT. Its SELECT still refers to COUNT(DISTINCT).
            let deduplicated_count =
                aggregates.len() == 1 && matches!(input.as_ref(), LogicalPlan::Distinct { .. });
            let projection_reference = |aggregate: &AggregateExpr| {
                let call = aggregate.as_function();
                if matches!(
                    aggregate,
                    AggregateExpr::Count { distinct: true, .. }
                        | AggregateExpr::Sum { distinct: true, .. }
                        | AggregateExpr::Avg { distinct: true, .. }
                        | AggregateExpr::StddevPop { distinct: true, .. }
                        | AggregateExpr::StddevSamp { distinct: true, .. }
                        | AggregateExpr::VariancePop { distinct: true, .. }
                        | AggregateExpr::VarianceSamp { distinct: true, .. }
                        | AggregateExpr::ApproxDistinct { as_count: true, .. }
                ) || (deduplicated_count && matches!(aggregate, AggregateExpr::Count { .. }))
                {
                    distinct_call(call)
                } else {
                    call
                }
            };
            if !complex && !force && !colliding {
                let bindings = aggregates
                    .iter()
                    .filter_map(|aggregate| {
                        let original = projection_reference(aggregate);
                        let ordinary = Expr::Function {
                            name: aggregate.written_name().into(),
                            args: aggregate.arguments(),
                        };
                        (ordinary != original).then_some((original, ordinary))
                    })
                    .collect();
                return Ok((
                    LogicalPlan::Aggregate {
                        input,
                        group_by,
                        aggregates,
                    },
                    bindings,
                ));
            }
            let mut projection = Vec::new();
            let mut bindings = Vec::new();
            for (i, expr) in group_by.iter_mut().enumerate() {
                let name = match expr {
                    Expr::Column(name) => name.clone(),
                    Expr::Alias { name, .. } => name.clone(),
                    _ => format!("__kaveon_group_{i}"),
                };
                let original = expr.clone();
                projection.push(Expr::Alias {
                    expr: Box::new(expr.clone()),
                    name: name.clone(),
                });
                let column = Expr::Column(name);
                bindings.push((original.clone(), column.clone()));
                if let Expr::Alias { name, .. } = original
                    && let Some(grouping_column) = name.strip_prefix("__kaveon_grouping_")
                {
                    bindings.push((
                        Expr::Function {
                            name: "GROUPING".to_owned(),
                            args: vec![Expr::Column(grouping_column.to_owned())],
                        },
                        column.clone(),
                    ));
                }
                *expr = column;
            }
            for (i, aggregate) in aggregates.iter_mut().enumerate() {
                if matches!(aggregate.argument(), Expr::Star) {
                    continue;
                }
                let original = projection_reference(aggregate);
                // A plain COUNT over a user-written DISTINCT subquery has the
                // same input shape as the single-aggregate rewrite.
                let ordinary = (deduplicated_count
                    && matches!(aggregate, AggregateExpr::Count { .. }))
                .then(|| aggregate.as_function());
                let name = format!("__kaveon_arg_{i}");
                projection.push(Expr::Alias {
                    expr: Box::new(aggregate.argument().clone()),
                    name: name.clone(),
                });
                *aggregate.argument_mut() = Expr::Column(name.clone());
                if let AggregateExpr::ArrayAgg { order_by, .. } = aggregate {
                    for (key_index, (expression, _, _)) in order_by.iter_mut().enumerate() {
                        let key_name = format!("__kaveon_order_{i}_{key_index}");
                        projection.push(Expr::Alias {
                            expr: Box::new(expression.clone()),
                            name: key_name.clone(),
                        });
                        *expression = Expr::Column(key_name);
                    }
                }
                if let AggregateExpr::ArrayAgg {
                    filter: Some(filter),
                    ..
                } = aggregate
                {
                    let filter_name = format!("__kaveon_filter_{i}");
                    projection.push(Expr::Alias {
                        expr: Box::new(filter.clone()),
                        name: filter_name.clone(),
                    });
                    *filter = Expr::Column(filter_name);
                }
                let output = Expr::Column(aggregate.output_name());
                if let Some(ordinary) = ordinary {
                    bindings.push((ordinary, output.clone()));
                }
                bindings.push((original, output));
            }
            Ok((
                LogicalPlan::Aggregate {
                    input: Box::new(LogicalPlan::Project {
                        input,
                        columns: projection,
                    }),
                    group_by,
                    aggregates,
                },
                bindings,
            ))
        }
        other => Ok((other, vec![])),
    }
}

fn replace_bound_expression(expr: Expr, bindings: &ExpressionBindings) -> Expr {
    if let Some((_, replacement)) = bindings.iter().find(|(original, _)| original == &expr) {
        return replacement.clone();
    }
    match expr {
        Expr::Alias { expr, name } => Expr::Alias {
            expr: Box::new(replace_bound_expression(*expr, bindings)),
            name,
        },
        Expr::Cast { expr, data_type } => Expr::Cast {
            expr: Box::new(replace_bound_expression(*expr, bindings)),
            data_type,
        },
        Expr::Extract { expr, field } => Expr::Extract {
            expr: Box::new(replace_bound_expression(*expr, bindings)),
            field,
        },
        Expr::BinaryOp { left, op, right } => Expr::BinaryOp {
            left: Box::new(replace_bound_expression(*left, bindings)),
            op,
            right: Box::new(replace_bound_expression(*right, bindings)),
        },
        Expr::IsNull(expr) => Expr::IsNull(Box::new(replace_bound_expression(*expr, bindings))),
        Expr::IsNotNull(expr) => {
            Expr::IsNotNull(Box::new(replace_bound_expression(*expr, bindings)))
        }
        Expr::Not(expr) => Expr::Not(Box::new(replace_bound_expression(*expr, bindings))),
        Expr::And(a, b) => Expr::And(
            Box::new(replace_bound_expression(*a, bindings)),
            Box::new(replace_bound_expression(*b, bindings)),
        ),
        Expr::Or(a, b) => Expr::Or(
            Box::new(replace_bound_expression(*a, bindings)),
            Box::new(replace_bound_expression(*b, bindings)),
        ),
        Expr::Function { name, args } if name == "GROUPING_ID" => {
            let resolved = args
                .into_iter()
                .map(|e| replace_bound_expression(e, bindings))
                .collect::<Vec<_>>();
            let grouping = resolved.iter().all(|expr| matches!(expr, Expr::Column(_)));
            if grouping {
                let argument_count = resolved.len();
                let mut value = Expr::Literal(ScalarValue::Int64(0));
                for (index, column) in resolved.into_iter().enumerate() {
                    let bit = replace_bound_expression(
                        Expr::Function {
                            name: "GROUPING".to_owned(),
                            args: vec![column],
                        },
                        bindings,
                    );
                    let weight = 1_i64 << (argument_count - index - 1);
                    value = Expr::BinaryOp {
                        left: Box::new(value),
                        op: BinaryOp::Plus,
                        right: Box::new(Expr::BinaryOp {
                            left: Box::new(bit),
                            op: BinaryOp::Multiply,
                            right: Box::new(Expr::Literal(ScalarValue::Int64(weight))),
                        }),
                    };
                }
                // Trino exposes GROUPING and GROUPING_ID as INTEGER. The
                // weighted sum is constructed with BIGINT literals to avoid
                // intermediate overflow; narrow only the final mask to the
                // protocol's declared result type.
                Expr::Cast {
                    expr: Box::new(replace_bound_expression(value, bindings)),
                    data_type: CastTarget::Int32,
                }
            } else {
                Expr::Function {
                    name,
                    args: resolved,
                }
            }
        }
        Expr::Function { name, args } => Expr::Function {
            name,
            args: args
                .into_iter()
                .map(|e| replace_bound_expression(e, bindings))
                .collect(),
        },
        Expr::WindowFunction {
            name,
            args,
            partition_by,
            order_by,
            frame,
        } => Expr::WindowFunction {
            name,
            args: args
                .into_iter()
                .map(|e| replace_bound_expression(e, bindings))
                .collect(),
            partition_by: partition_by
                .into_iter()
                .map(|e| replace_bound_expression(e, bindings))
                .collect(),
            order_by: order_by
                .into_iter()
                .map(|(e, b, nulls_first)| (replace_bound_expression(e, bindings), b, nulls_first))
                .collect(),
            frame,
        },
        Expr::Case {
            operand,
            when_then,
            else_expr,
        } => Expr::Case {
            operand: operand.map(|e| Box::new(replace_bound_expression(*e, bindings))),
            when_then: when_then
                .into_iter()
                .map(|(a, b)| {
                    (
                        replace_bound_expression(a, bindings),
                        replace_bound_expression(b, bindings),
                    )
                })
                .collect(),
            else_expr: else_expr.map(|e| Box::new(replace_bound_expression(*e, bindings))),
        },
        other => other,
    }
}

fn build_projection(
    plan: LogicalPlan,
    projection: &[ast::SelectItem],
    has_aggregates: bool,
) -> Result<LogicalPlan> {
    let mut columns = Vec::new();
    let mut is_star = false;
    let mut has_qualified_star = false;
    // Names this SELECT list has bound so far, so a later item referring to
    // one is caught where the alias is visible.
    let mut bound_aliases: Vec<String> = Vec::new();

    for item in projection {
        match item {
            ast::SelectItem::UnnamedExpr(expr) => {
                columns.push(ast_projection_expr_to_expr(expr)?);
            }
            ast::SelectItem::ExprWithAlias { expr, alias } => {
                // An alias bound earlier in this same SELECT list cannot be
                // referred to by a later item, for the same reason WHERE
                // cannot refer to one: the list is computed from the input
                // row, not from itself. Refused here rather than left to
                // reach storage, where it surfaced as a missing Parquet
                // column and named the wrong thing.
                for bound in &bound_aliases {
                    if references_bare_identifier(expr, bound) {
                        return Err(sql_err(format!(
                            "the SELECT list cannot refer to its own alias '{bound}'; every item is computed from the input row. Repeat the expression, or compute it in a subquery and select from that"
                        )));
                    }
                }
                let e = ast_projection_expr_to_expr(expr)?;
                bound_aliases.push(alias.value.clone());
                columns.push(Expr::Alias {
                    expr: Box::new(e),
                    name: alias.value.clone(),
                });
            }
            ast::SelectItem::Wildcard(_) => {
                is_star = true;
                columns.push(Expr::Star);
            }
            ast::SelectItem::QualifiedWildcard(_, _) => {
                if let ast::SelectItem::QualifiedWildcard(name, _) = item {
                    has_qualified_star = true;
                    columns.push(Expr::Column(format!("{}.*", name)));
                }
            }
        }
    }

    for column in &mut columns {
        bind_opaque_operations(&plan, column)?;
    }
    if is_star
        && !has_qualified_star
        && columns.len() == 1
        && !has_aggregates
        && !contains_using_join(&plan)
    {
        return Ok(plan);
    }

    Ok(LogicalPlan::Project {
        input: Box::new(plan),
        columns,
    })
}

fn contains_using_join(plan: &LogicalPlan) -> bool {
    match plan {
        LogicalPlan::Join {
            left,
            right,
            using_columns,
            ..
        } => using_columns.is_some() || contains_using_join(left) || contains_using_join(right),
        LogicalPlan::Filter { input, .. }
        | LogicalPlan::Project { input, .. }
        | LogicalPlan::Sort { input, .. }
        | LogicalPlan::Limit { input, .. }
        | LogicalPlan::Offset { input, .. }
        | LogicalPlan::Distinct { input }
        | LogicalPlan::Window { input, .. }
        | LogicalPlan::Aggregate { input, .. } => contains_using_join(input),
        LogicalPlan::Union { inputs, .. } => inputs.iter().any(contains_using_join),
        LogicalPlan::Intersect { left, right, .. } | LogicalPlan::Except { left, right, .. } => {
            contains_using_join(left) || contains_using_join(right)
        }
        LogicalPlan::SemiJoin { left, right, .. } | LogicalPlan::AntiJoin { left, right, .. } => {
            contains_using_join(left) || contains_using_join(right)
        }
        LogicalPlan::Scan { .. } | LogicalPlan::Unnest { .. } => false,
    }
}

/// Keep date predicates in their compact day-number form for storage pruning,
/// but preserve the SQL type when a DATE literal is projected to a client.
fn ast_projection_expr_to_expr(expr: &ast::Expr) -> Result<Expr> {
    if let ast::Expr::TypedString {
        data_type: ast::DataType::Date,
        value,
    } = expr
    {
        parse_date_days(value)
            .ok_or_else(|| sql_err(format!("invalid DATE literal: '{value}'")))?;
        return Ok(Expr::Cast {
            expr: Box::new(Expr::Literal(ScalarValue::Utf8(value.clone()))),
            data_type: CastTarget::Date32,
        });
    }
    ast_expr_to_expr(expr)
}

/// Fabric's `ORDER BY ALL` sorts by each explicitly projected expression, in
/// projection order. Keep this expansion T-SQL-specific: generic `ORDER BY`
/// behavior and its dialect-specific NULL defaults are unchanged.
fn expand_tsql_order_by_all(
    query: &ast::Query,
    order_by: &ast::OrderBy,
) -> Result<Option<Vec<ast::OrderByExpr>>> {
    let is_all_expr = |item: &ast::OrderByExpr| {
        matches!(
            &item.expr,
            ast::Expr::Identifier(identifier)
                if identifier.quote_style.is_none() && identifier.value.eq_ignore_ascii_case("ALL")
        )
    };
    if !order_by.exprs.iter().any(is_all_expr) {
        return Ok(None);
    }
    if order_by.exprs.len() != 1 || !is_all_expr(&order_by.exprs[0]) {
        return Err(sql_err(
            "ORDER BY ALL cannot be combined with other sort keys",
        ));
    }

    if order_by.interpolate.is_some()
        || order_by.exprs[0].with_fill.is_some()
        || order_by.exprs[0].nulls_first.is_some()
    {
        return Err(sql_err(
            "ORDER BY ALL does not support interpolation, WITH FILL, or explicit NULL ordering",
        ));
    }
    let ast::SetExpr::Select(select) = query.body.as_ref() else {
        return Err(sql_err("ORDER BY ALL requires a SELECT query body"));
    };
    if select.projection.is_empty()
        || select.projection.iter().any(|item| {
            matches!(
                item,
                ast::SelectItem::Wildcard(_) | ast::SelectItem::QualifiedWildcard(_, _)
            )
        })
    {
        return Err(sql_err(
            "ORDER BY ALL requires an explicit, non-wildcard select list",
        ));
    }

    // Duplicate aliases make the projected result ambiguous for clients and
    // for downstream order-key binding. Fail closed rather than guessing.
    let mut aliases = std::collections::HashSet::new();
    for item in &select.projection {
        if let ast::SelectItem::ExprWithAlias { alias, .. } = item
            && !aliases.insert(alias.value.to_lowercase())
        {
            return Err(sql_err("ORDER BY ALL requires unique select-list aliases"));
        }
    }

    let requested = &order_by.exprs[0];
    let asc = requested.asc.unwrap_or(true);
    // Fabric defines NULL as the lowest value for this shorthand, irrespective
    // of direction: first in ASC and last in DESC.
    let nulls_first = Some(asc);
    let mut expanded = Vec::with_capacity(select.projection.len());
    for item in &select.projection {
        let expr = match item {
            ast::SelectItem::UnnamedExpr(expr) | ast::SelectItem::ExprWithAlias { expr, .. } => {
                expr.clone()
            }
            ast::SelectItem::Wildcard(_) | ast::SelectItem::QualifiedWildcard(_, _) => {
                unreachable!("wildcards rejected above")
            }
        };
        expanded.push(ast::OrderByExpr {
            expr,
            asc: Some(asc),
            nulls_first,
            with_fill: None,
        });
    }
    Ok(Some(expanded))
}

/// The sorted plan and, when a key had to be carried through the
/// projection, the visible columns to re-project at the top.
fn build_order_by(
    plan: LogicalPlan,
    order_by: &[ast::OrderByExpr],
    bindings: &ExpressionBindings,
) -> Result<(LogicalPlan, Option<Vec<Expr>>)> {
    if order_by.is_empty() {
        return Ok((plan, None));
    }
    let mut items = Vec::new();
    for ob in order_by {
        let expr = replace_bound_expression(ast_expr_to_expr(&ob.expr)?, bindings);
        let asc = ob.asc.unwrap_or(true);
        // Trino defaults to NULLS LAST for ascending and NULLS FIRST for
        // descending order. Preserve that default while honoring an explicit
        // NULLS FIRST/LAST clause.
        let nulls_first = ob.nulls_first.unwrap_or(!asc);
        items.push((expr, asc, nulls_first));
    }
    let (plan, visible) = bind_order_keys_to_projection(plan, &mut items)?;
    Ok((
        LogicalPlan::Sort {
            input: Box::new(plan),
            order_by: items,
        },
        visible,
    ))
}

/// An ORDER BY expression that repeats a select item — `ORDER BY COUNT(*)`
/// beside `SELECT k, COUNT(*)` — orders by that item's output column. An
/// item without a name receives one (`expr_<position>`) so the key can
/// name it.
fn bind_order_keys_to_projection(
    plan: LogicalPlan,
    keys: &mut [OrderKey],
) -> Result<(LogicalPlan, Option<Vec<Expr>>)> {
    let LogicalPlan::Project { input, mut columns } = plan else {
        return Ok((plan, None));
    };
    if columns.iter().any(|column| matches!(column, Expr::Star)) {
        return Ok((LogicalPlan::Project { input, columns }, None));
    }
    let output_names = |columns: &[Expr]| {
        columns
            .iter()
            .filter_map(|column| match column {
                Expr::Alias { name, .. } => Some(name.clone()),
                Expr::Column(name) => Some(name.rsplit('.').next().unwrap_or(name).to_owned()),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let visible = columns.clone();
    let mut hidden = Vec::new();
    for (key, _, _) in keys.iter_mut() {
        // Trino treats a positive integer in ORDER BY as a one-based select
        // item ordinal. Resolve it to the projected output name before the
        // sort is planned; leaving it as a literal would silently produce an
        // unsorted result.
        if let Expr::Literal(ScalarValue::Int64(ordinal)) = key {
            let position = ordinal
                .checked_sub(1)
                .and_then(|value| usize::try_from(value).ok())
                .ok_or_else(|| sql_err("ORDER BY position must be greater than zero"))?;
            if position >= columns.len() {
                return Err(sql_err(format!(
                    "ORDER BY position {ordinal} is not in the select list"
                )));
            }
            let selected = columns[position].clone();
            let name = match selected {
                Expr::Alias { name, .. } => name,
                Expr::Column(name) => name,
                other => {
                    let name = format!("expr_{position}");
                    columns[position] = Expr::Alias {
                        expr: Box::new(other),
                        name: name.clone(),
                    };
                    name
                }
            };
            *key = Expr::Column(name);
            continue;
        }
        if let Expr::Column(name) = key {
            // `ORDER BY u.country` when the query selects `u.country AS
            // user_country` orders by that output column.
            let aliased = columns.iter().find_map(|column| match column {
                Expr::Alias { expr, name: alias }
                    if matches!(expr.as_ref(), Expr::Column(selected) if selected == name) =>
                {
                    Some(alias.clone())
                }
                _ => None,
            });
            if let Some(alias) = aliased {
                *key = Expr::Column(alias);
                continue;
            }
            // A column the query does not select rides along through the
            // sort; the caller re-projects the visible columns above. A
            // qualified key is selected only by the same qualified column
            // (`t.country` does not stand in for `u.country`); a bare key
            // by any column of that name.
            let selected_exactly = columns
                .iter()
                .any(|column| matches!(column, Expr::Column(selected) if selected == name));
            let bare = name.rsplit('.').next().unwrap_or(name).to_owned();
            let selected_bare = !name.contains('.') && output_names(&columns).contains(&bare);
            if !selected_exactly && !selected_bare && !hidden.contains(name) {
                hidden.push(name.clone());
                columns.push(Expr::Column(name.clone()));
            }
            continue;
        }
        if matches!(key, Expr::Literal(_)) {
            continue;
        }
        let position = columns.iter().position(|column| match column {
            Expr::Alias { expr, .. } => expr.as_ref() == key,
            other => other == key,
        });
        let Some(position) = position else {
            continue;
        };
        let name = match &columns[position] {
            Expr::Alias { name, .. } => name.clone(),
            other => {
                let name = format!("expr_{position}");
                columns[position] = Expr::Alias {
                    expr: Box::new(other.clone()),
                    name: name.clone(),
                };
                name
            }
        };
        *key = Expr::Column(name);
    }
    let visible = (!hidden.is_empty()).then(|| {
        visible
            .iter()
            .enumerate()
            .map(|(position, column)| match column {
                Expr::Alias { name, .. } => Expr::Column(name.clone()),
                Expr::Column(name) => Expr::Column(name.clone()),
                other => {
                    // An unnamed expression is addressed by the name it
                    // received in the extended projection.
                    let name = format!("expr_{position}");
                    columns[position] = Expr::Alias {
                        expr: Box::new(other.clone()),
                        name: name.clone(),
                    };
                    Expr::Column(name)
                }
            })
            .collect::<Vec<_>>()
    });
    Ok((LogicalPlan::Project { input, columns }, visible))
}

/// The row count a `SELECT TOP n` asks for, as the expression LIMIT would
/// have carried.
///
/// Returns `None` when the statement has no TOP. The quantity is required to
/// be a plain count: `TOP n PERCENT` and `WITH TIES` are refused rather than
/// approximated, because both change which rows come back and a limit that
/// returns the wrong rows is the fault this exists to remove.
fn select_top(body: &ast::SetExpr) -> Result<Option<ast::Expr>> {
    let ast::SetExpr::Select(select) = body else {
        return Ok(None);
    };
    let Some(top) = &select.top else {
        return Ok(None);
    };
    if top.percent {
        return Ok(None);
    }
    if top.with_ties {
        return Ok(None);
    }
    match &top.quantity {
        Some(ast::TopQuantity::Expr(expr)) => Ok(Some(expr.clone())),
        Some(ast::TopQuantity::Constant(count)) => Ok(Some(ast::Expr::Value(ast::Value::Number(
            count.to_string(),
            false,
        )))),
        // `TOP` with no quantity is not a bound at all.
        None => Err(sql_err("TOP requires a row count")),
    }
}

fn select_top_with_ties(body: &ast::SetExpr) -> Result<Option<ast::Expr>> {
    let ast::SetExpr::Select(select) = body else {
        return Ok(None);
    };
    let Some(top) = &select.top else {
        return Ok(None);
    };
    if !top.with_ties || top.percent {
        return Ok(None);
    }
    match &top.quantity {
        Some(ast::TopQuantity::Expr(expr)) => Ok(Some(expr.clone())),
        Some(ast::TopQuantity::Constant(count)) => Ok(Some(ast::Expr::Value(ast::Value::Number(
            count.to_string(),
            false,
        )))),
        None => Err(sql_err("TOP WITH TIES requires a row count")),
    }
}

fn select_top_percent(body: &ast::SetExpr) -> Result<Option<ast::Expr>> {
    let ast::SetExpr::Select(select) = body else {
        return Ok(None);
    };
    let Some(top) = &select.top else {
        return Ok(None);
    };
    if !top.percent {
        return Ok(None);
    }
    match &top.quantity {
        Some(ast::TopQuantity::Expr(expr)) => Ok(Some(expr.clone())),
        Some(ast::TopQuantity::Constant(count)) => Ok(Some(ast::Expr::Value(ast::Value::Number(
            count.to_string(),
            false,
        )))),
        None => Err(sql_err("TOP PERCENT requires a percentage")),
    }
}

fn select_top_percent_with_ties(body: &ast::SetExpr) -> bool {
    let ast::SetExpr::Select(select) = body else {
        return false;
    };
    select
        .top
        .as_ref()
        .is_some_and(|top| top.percent && top.with_ties)
}

fn build_limit_offset(
    plan: LogicalPlan,
    limit: &Option<ast::Expr>,
    offset: &Option<ast::Offset>,
    fetch: Option<&ast::Fetch>,
    top_percent: Option<&ast::Expr>,
    top_percent_with_ties: bool,
) -> Result<LogicalPlan> {
    let offset_count = match offset {
        Some(ast::Offset { value, .. }) => ast_expr_to_usize(value)?,
        None => 0,
    };
    let fetch_percent = match top_percent {
        Some(percent) => Some(ast_expr_to_fetch_percent(percent)?),
        None => match fetch {
            Some(fetch) if fetch.percent => {
                let quantity = fetch
                    .quantity
                    .as_ref()
                    .ok_or_else(|| sql_err("FETCH PERCENT requires a percentage"))?;
                Some(ast_expr_to_fetch_percent(quantity)?)
            }
            _ => None,
        },
    };
    let fetch_limit = match fetch {
        None => None,
        Some(fetch) if fetch.percent => None,
        Some(fetch) => Some(
            fetch
                .quantity
                .as_ref()
                .ok_or_else(|| sql_err("FETCH requires a row count"))?,
        ),
    };
    let with_ties = top_percent_with_ties || fetch.is_some_and(|fetch| fetch.with_ties);
    if let Some(percent) = fetch_percent {
        if limit.is_some() {
            return Err(sql_err("LIMIT and FETCH cannot both be specified"));
        }
        if with_ties && !matches!(plan, LogicalPlan::Sort { .. }) {
            return Err(sql_err(
                "FETCH PERCENT WITH TIES requires an ORDER BY clause",
            ));
        }
        let (order_by, input) = match plan {
            LogicalPlan::Sort { input, order_by } => (order_by, *input),
            other => (Vec::new(), other),
        };
        let total = Expr::WindowFunction {
            name: "COUNT".to_owned(),
            args: vec![Expr::Star],
            partition_by: Vec::new(),
            order_by: Vec::new(),
            frame: Some(WindowFrame {
                units: WindowFrameUnits::Rows,
                start: WindowFrameBound::UnboundedPreceding,
                end: WindowFrameBound::UnboundedFollowing,
            }),
        };
        let rank = Expr::WindowFunction {
            name: if with_ties {
                "RANK".to_owned()
            } else {
                "ROW_NUMBER".to_owned()
            },
            args: Vec::new(),
            partition_by: Vec::new(),
            order_by: order_by.clone(),
            frame: None,
        };
        let total_name = format!("__kaveon_window_{total:?}");
        let rank_name = format!("__kaveon_window_{rank:?}");
        let threshold = Expr::Function {
            name: "CEIL".to_owned(),
            args: vec![Expr::BinaryOp {
                left: Box::new(Expr::BinaryOp {
                    left: Box::new(Expr::Column(total_name)),
                    op: BinaryOp::Multiply,
                    right: Box::new(percent),
                }),
                op: BinaryOp::Divide,
                right: Box::new(Expr::Literal(ScalarValue::Float64(100.0))),
            }],
        };
        let bounded = LogicalPlan::Filter {
            input: Box::new(LogicalPlan::Window {
                input: Box::new(input),
                window_exprs: vec![total, rank],
            }),
            predicate: Expr::BinaryOp {
                left: Box::new(Expr::Column(rank_name)),
                op: BinaryOp::Le,
                right: Box::new(threshold),
            },
        };
        return if offset_count == 0 {
            Ok(if order_by.is_empty() {
                bounded
            } else {
                LogicalPlan::Sort {
                    input: Box::new(bounded),
                    order_by,
                }
            })
        } else {
            Ok(LogicalPlan::Offset {
                input: Box::new(if order_by.is_empty() {
                    bounded
                } else {
                    LogicalPlan::Sort {
                        input: Box::new(bounded),
                        order_by,
                    }
                }),
                count: offset_count,
            })
        };
    }
    match (limit, fetch_limit) {
        (Some(_), Some(_)) => Err(sql_err("LIMIT and FETCH cannot both be specified")),
        (None, None) if offset_count == 0 => Ok(plan),
        (None, None) => Ok(LogicalPlan::Offset {
            input: Box::new(plan),
            count: offset_count,
        }),
        (Some(expr), None) => {
            if matches!(expr, ast::Expr::Identifier(identifier) if identifier.value.eq_ignore_ascii_case("ALL"))
            {
                return if offset_count == 0 {
                    Ok(plan)
                } else {
                    Ok(LogicalPlan::Offset {
                        input: Box::new(plan),
                        count: offset_count,
                    })
                };
            }
            let count = ast_expr_to_usize(expr)?;
            let plan = if offset_count == 0 {
                plan
            } else {
                LogicalPlan::Offset {
                    input: Box::new(plan),
                    count: offset_count,
                }
            };
            Ok(LogicalPlan::Limit {
                input: Box::new(plan),
                count,
            })
        }
        (None, Some(expr)) => {
            let count = ast_expr_to_usize(expr)?;
            if !with_ties {
                let plan = if offset_count == 0 {
                    plan
                } else {
                    LogicalPlan::Offset {
                        input: Box::new(plan),
                        count: offset_count,
                    }
                };
                return Ok(LogicalPlan::Limit {
                    input: Box::new(plan),
                    count,
                });
            }
            let LogicalPlan::Sort { input, order_by } = plan else {
                return Err(sql_err("FETCH WITH TIES requires an ORDER BY clause"));
            };
            // The tie-breaking rank is an implementation detail. Preserve
            // the sorted input's output columns so the rank does not become
            // part of the SQL result schema. The outer ORDER BY may have
            // carried additional non-visible keys; retain those here so its
            // existing final projection can still remove them afterwards.
            let visible_columns = plan_output_columns(&input)
                .map(|columns| columns.into_iter().map(Expr::Column).collect::<Vec<_>>());
            let rank = Expr::WindowFunction {
                name: "RANK".to_owned(),
                args: Vec::new(),
                partition_by: Vec::new(),
                order_by: order_by.clone(),
                frame: None,
            };
            let rank_name = format!("__kaveon_window_{rank:?}");
            let ranked = LogicalPlan::Window {
                input,
                window_exprs: vec![rank],
            };
            let bounded = LogicalPlan::Filter {
                input: Box::new(ranked),
                predicate: Expr::BinaryOp {
                    left: Box::new(Expr::Column(rank_name)),
                    op: kaveon_core::BinaryOp::Le,
                    right: Box::new(Expr::Literal(ScalarValue::Int64(
                        i64::try_from(offset_count.saturating_add(count))
                            .map_err(|_| sql_err("FETCH row count is too large"))?,
                    ))),
                },
            };
            let bounded = if offset_count == 0 {
                bounded
            } else {
                LogicalPlan::Offset {
                    input: Box::new(bounded),
                    count: offset_count,
                }
            };
            let sorted = LogicalPlan::Sort {
                input: Box::new(bounded),
                order_by,
            };
            Ok(match visible_columns {
                Some(columns) => LogicalPlan::Project {
                    input: Box::new(sorted),
                    columns,
                },
                None => sorted,
            })
        }
    }
}

fn ast_expr_to_fetch_percent(expr: &ast::Expr) -> Result<Expr> {
    let value = ast_expr_to_expr(expr)?;
    let numeric = match value {
        Expr::Literal(ScalarValue::Int64(value)) => value as f64,
        Expr::Literal(ScalarValue::Float64(value)) => value,
        Expr::Literal(ScalarValue::Decimal128 { value, scale, .. }) => {
            value as f64 / 10_f64.powi(scale as i32)
        }
        _ => return Err(sql_err("FETCH PERCENT must be a literal number")),
    };
    if !numeric.is_finite() || !(0.0..=100.0).contains(&numeric) {
        return Err(sql_err("FETCH PERCENT must be between 0 and 100"));
    }
    Ok(Expr::Literal(ScalarValue::Float64(numeric)))
}

fn ast_expr_to_usize(expr: &ast::Expr) -> Result<usize> {
    match expr {
        ast::Expr::Value(v) => match v {
            ast::Value::Number(n, _) => n
                .parse::<usize>()
                .map_err(|_| sql_err(format!("invalid limit: {n}"))),
            _ => Err(sql_err("LIMIT must be a number")),
        },
        _ => Err(sql_err("LIMIT must be a literal number")),
    }
}

/// Days since 1970-01-01 for a `YYYY-MM-DD` string (proleptic Gregorian).
fn parse_date_days(value: &str) -> Option<i64> {
    kaveon_core::predicate::date_literal_days(value)
}

fn split_timestamp_zone(value: &str) -> Option<(&str, &str)> {
    let value = value.trim();
    if let Some((local, zone)) = value.rsplit_once(char::is_whitespace)
        && (is_well_formed_iana_timezone_id(zone) || is_supported_fixed_timezone(zone))
    {
        return Some((local.trim_end(), zone));
    }
    // ISO timestamps may also attach the offset directly to the clock.
    let (local, zone) = value.split_at_checked(value.len().checked_sub(6)?)?;
    (local.len() > 10 && is_supported_fixed_timezone(zone)).then_some((local, zone))
}

fn timestamp_literal_has_explicit_zone(value: &str) -> bool {
    let value = value.trim();
    value.ends_with('Z')
        || value.ends_with('z')
        || value
            .char_indices()
            .any(|(index, character)| index > 10 && matches!(character, '+' | '-'))
}

/// Validate before Arrow conversion so a malformed SQL literal is reported
/// as such, rather than an error from a downstream scalar function.
fn normalize_protocol_time(value: &mut String) -> Result<()> {
    let invalid = || KaveonError::InvalidLiteral(format!("invalid TIME literal: '{value}'"));
    let text = value.trim();
    let (clock, zone) = text
        .find(['+', '-'])
        .map_or((text, ""), |i| text.split_at(i));
    if !zone.is_empty() && !is_supported_fixed_timezone(zone) {
        return Err(invalid());
    }
    let time = clock.trim_end();
    let (hms, fraction) = time
        .split_once('.')
        .map_or((time, None), |(clock, f)| (clock, Some(f)));
    let mut parts = hms.split(':');
    let component = |value: Option<&str>, max: u8| -> Result<u8> {
        let part = value.ok_or_else(invalid)?;
        if part.len() > 2 || !part.bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid());
        }
        part.parse::<u8>()
            .ok()
            .filter(|n| *n <= max)
            .ok_or_else(invalid)
    };
    let hour = component(parts.next(), 23)?;
    let minute = component(parts.next(), 59)?;
    let seconds = parts.next();
    if parts.next().is_some() {
        return Err(invalid());
    }
    let second = component(seconds.or(Some("0")), 59)?;
    if let Some(f) = fraction {
        if seconds.is_none() || f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid());
        }
        if f.len() > 12 {
            return Err(arrow::error::ArrowError::ArithmeticOverflow(
                "TIME precision exceeds 12 digits".into(),
            )
            .into());
        }
    }
    let fraction = fraction.map_or_else(String::new, |digits| format!(".{digits}"));
    *value = format!("{hour:02}:{minute:02}:{second:02}{fraction}{zone}");
    Ok(())
}

fn time_literal_has_explicit_zone(value: &str) -> bool {
    let value = value.trim();
    value.ends_with('Z')
        || value.ends_with('z')
        || value
            .char_indices()
            .any(|(index, character)| index > 7 && matches!(character, '+' | '-'))
}

fn ast_expr_to_expr(expr: &ast::Expr) -> Result<Expr> {
    match expr {
        ast::Expr::Identifier(ident) => Ok(Expr::Column(ident.value.clone())),
        ast::Expr::CompoundIdentifier(parts) => {
            let name = parts
                .iter()
                .map(|p| p.value.as_str())
                .collect::<Vec<_>>()
                .join(".");
            Ok(Expr::Column(name))
        }
        ast::Expr::Value(v) => ast_value_to_expr(v),
        ast::Expr::BinaryOp { left, op, right } => {
            if let Some(expr) = interval_arithmetic(left, op, right)? {
                return Ok(expr);
            }
            let l = ast_expr_to_expr(left)?;
            let r = ast_expr_to_expr(right)?;
            match ast_binop_to_binop(op) {
                Some(binop) => Ok(Expr::BinaryOp {
                    left: Box::new(l),
                    op: binop,
                    right: Box::new(r),
                }),
                None => match op {
                    ast::BinaryOperator::And => Ok(Expr::And(Box::new(l), Box::new(r))),
                    ast::BinaryOperator::Or => Ok(Expr::Or(Box::new(l), Box::new(r))),
                    _ => Err(sql_err(format!("unsupported operator: {op}"))),
                },
            }
        }
        ast::Expr::UnaryOp {
            op: ast::UnaryOperator::Not,
            expr,
        } => {
            let inner = ast_expr_to_expr(expr)?;
            Ok(Expr::Not(Box::new(inner)))
        }
        ast::Expr::UnaryOp {
            op: ast::UnaryOperator::Minus,
            expr,
        } => {
            // The positive magnitude of BIGINT_MIN cannot be lowered to
            // i64. Handle the signed literal before numeric promotion.
            if let ast::Expr::Value(ast::Value::Number(n, _)) = expr.as_ref()
                && n.parse::<u64>().ok() == Some(i64::MIN.unsigned_abs())
            {
                return Ok(Expr::Literal(ScalarValue::Int64(i64::MIN)));
            }
            let inner = ast_expr_to_expr(expr)?;
            // Subtraction from positive zero loses the sign of -0.0.
            if let Expr::Literal(ScalarValue::Float64(value)) = inner {
                return Ok(Expr::Literal(ScalarValue::Float64(-value)));
            }
            Ok(Expr::BinaryOp {
                left: Box::new(Expr::Literal(ScalarValue::Int64(0))),
                op: BinaryOp::Minus,
                right: Box::new(inner),
            })
        }
        ast::Expr::IsNull(expr) => Ok(Expr::IsNull(Box::new(ast_expr_to_expr(expr)?))),
        ast::Expr::IsNotNull(expr) => Ok(Expr::IsNotNull(Box::new(ast_expr_to_expr(expr)?))),
        ast::Expr::IsDistinctFrom(left, right) => {
            let left = ast_expr_to_expr(left)?;
            let right = ast_expr_to_expr(right)?;
            Ok(null_safe_comparison(left, right, false))
        }
        ast::Expr::IsNotDistinctFrom(left, right) => {
            let left = ast_expr_to_expr(left)?;
            let right = ast_expr_to_expr(right)?;
            Ok(null_safe_comparison(left, right, true))
        }
        ast::Expr::Nested(inner) => ast_expr_to_expr(inner),
        ast::Expr::Function(func) => ast_function_to_expr(func),
        ast::Expr::Lambda(lambda) => {
            if !(1..=3).contains(&lambda.params.len()) {
                return Err(sql_err("lambda must have one, two, or three parameters"));
            }
            // Keep the closure as an expression node so it is serialized with
            // the logical plan and evaluated at the array operator boundary.
            // Parameter names are literal metadata; the body remains an Expr
            // and therefore retains normal SQL operator/function semantics.
            let mut args = lambda
                .params
                .iter()
                .map(|param| Expr::Literal(ScalarValue::Utf8(param.value.clone())))
                .collect::<Vec<_>>();
            args.push(ast_expr_to_expr(&lambda.body)?);
            Ok(Expr::Function {
                name: "__KAVEON_LAMBDA".into(),
                args,
            })
        }
        ast::Expr::CompositeAccess { expr, key } => Ok(Expr::Function {
            name: "ROW_FIELD".into(),
            args: vec![
                ast_expr_to_expr(expr)?,
                Expr::Literal(ScalarValue::Utf8(key.value.clone())),
            ],
        }),
        ast::Expr::MapAccess { column, keys } => {
            if keys.is_empty() {
                return Err(sql_err("map access requires a key"));
            }
            let mut value = ast_expr_to_expr(column)?;
            for key in keys {
                value = Expr::Function {
                    name: "MAP_ELEMENT_AT".into(),
                    args: vec![value, ast_expr_to_expr(&key.key)?],
                };
            }
            Ok(value)
        }
        ast::Expr::Subscript { expr, subscript } => match subscript.as_ref() {
            ast::Subscript::Index { index } => Ok(Expr::Function {
                // The subscript operator has stricter array bounds semantics
                // than ELEMENT_AT: Trino raises INVALID_FUNCTION_ARGUMENT
                // for index zero or an out-of-range array index, while
                // ELEMENT_AT returns NULL for those positions.
                name: "SUBSCRIPT".into(),
                args: vec![ast_expr_to_expr(expr)?, ast_expr_to_expr(index)?],
            }),
            ast::Subscript::Slice {
                lower_bound,
                upper_bound,
                stride,
            } => Ok(Expr::Function {
                name: "ARRAY_SLICE".into(),
                args: vec![
                    ast_expr_to_expr(expr)?,
                    lower_bound
                        .as_ref()
                        .map(ast_expr_to_expr)
                        .transpose()?
                        .unwrap_or(Expr::Literal(ScalarValue::Null)),
                    upper_bound
                        .as_ref()
                        .map(ast_expr_to_expr)
                        .transpose()?
                        .unwrap_or(Expr::Literal(ScalarValue::Null)),
                    stride
                        .as_ref()
                        .map(ast_expr_to_expr)
                        .transpose()?
                        .unwrap_or(Expr::Literal(ScalarValue::Int64(1))),
                ],
            }),
        },
        // `ARRAY[…]` is carried as a call named ARRAY. The executor evaluates
        // homogeneous literals as typed Arrow lists; aggregate lowering also
        // consumes constant percentile lists here.
        ast::Expr::Array(array) => Ok(Expr::Function {
            name: "ARRAY".into(),
            args: array
                .elem
                .iter()
                .map(ast_expr_to_expr)
                .collect::<Result<_>>()?,
        }),
        ast::Expr::Wildcard(_) => Ok(Expr::Star),

        // ── CASE ────────────────────────────────────────────────────────
        ast::Expr::Case {
            operand,
            conditions,
            results,
            else_result,
        } => {
            let operand = operand
                .as_ref()
                .map(|e| ast_expr_to_expr(e).map(Box::new))
                .transpose()?;
            let when_then: Vec<(Expr, Expr)> = conditions
                .iter()
                .zip(results.iter())
                .map(|(c, r)| Ok((ast_expr_to_expr(c)?, ast_expr_to_expr(r)?)))
                .collect::<Result<_>>()?;
            let else_expr = else_result
                .as_ref()
                .map(|e| ast_expr_to_expr(e).map(Box::new))
                .transpose()?;
            Ok(Expr::Case {
                operand,
                when_then,
                else_expr,
            })
        }

        // ── LIKE / ILIKE ────────────────────────────────────────────────
        ast::Expr::Like {
            expr,
            pattern,
            negated,
            ..
        } => Ok(Expr::Like {
            expr: Box::new(ast_expr_to_expr(expr)?),
            pattern: Box::new(ast_expr_to_expr(pattern)?),
            negated: *negated,
            case_insensitive: false,
        }),
        ast::Expr::ILike {
            expr,
            pattern,
            negated,
            ..
        } => Ok(Expr::Like {
            expr: Box::new(ast_expr_to_expr(expr)?),
            pattern: Box::new(ast_expr_to_expr(pattern)?),
            negated: *negated,
            case_insensitive: true,
        }),

        // ── BETWEEN ─────────────────────────────────────────────────────
        ast::Expr::Between {
            expr,
            low,
            high,
            negated,
        } => Ok(Expr::Between {
            expr: Box::new(ast_expr_to_expr(expr)?),
            low: Box::new(ast_expr_to_expr(low)?),
            high: Box::new(ast_expr_to_expr(high)?),
            negated: *negated,
        }),

        // ── IN (list) ───────────────────────────────────────────────────
        ast::Expr::InList {
            expr,
            list,
            negated,
        } => {
            let e = ast_expr_to_expr(expr)?;
            let items: Vec<Expr> = list.iter().map(ast_expr_to_expr).collect::<Result<_>>()?;
            Ok(Expr::InList {
                expr: Box::new(e),
                list: items,
                negated: *negated,
            })
        }

        // Trino's `value [NOT] IN UNNEST(array)` has the same three-valued
        // membership semantics as CONTAINS for the typed list values the
        // executor supports. Keep the lowering explicit so this does not
        // imply row-producing UNNEST support in FROM.
        ast::Expr::InUnnest {
            expr,
            array_expr,
            negated,
        } => {
            let contains = Expr::Function {
                name: "CONTAINS".into(),
                args: vec![ast_expr_to_expr(array_expr)?, ast_expr_to_expr(expr)?],
            };
            if *negated {
                Ok(Expr::Not(Box::new(contains)))
            } else {
                Ok(contains)
            }
        }

        // Equality forms are equivalent to membership and use the same
        // vectorized nullable path. Other operators lower to an explicit
        // reduction so empty-array and NULL rules stay visible in execution.
        ast::Expr::AnyOp {
            left,
            compare_op: ast::BinaryOperator::Eq,
            right,
            ..
        } => Ok(Expr::Function {
            name: "CONTAINS".into(),
            args: vec![ast_expr_to_expr(right)?, ast_expr_to_expr(left)?],
        }),
        ast::Expr::AnyOp {
            left,
            compare_op,
            right,
            ..
        } => {
            let suffix = match compare_op {
                ast::BinaryOperator::NotEq => "NE",
                ast::BinaryOperator::Lt => "LT",
                ast::BinaryOperator::LtEq => "LE",
                ast::BinaryOperator::Gt => "GT",
                ast::BinaryOperator::GtEq => "GE",
                other => {
                    return Err(sql_err(format!(
                        "unsupported quantified comparison: {other}"
                    )));
                }
            };
            Ok(Expr::Function {
                name: format!("ARRAY_ANY_{suffix}"),
                args: vec![ast_expr_to_expr(right)?, ast_expr_to_expr(left)?],
            })
        }
        ast::Expr::AllOp {
            left,
            compare_op: ast::BinaryOperator::NotEq,
            right,
        } => Ok(Expr::Not(Box::new(Expr::Function {
            name: "CONTAINS".into(),
            args: vec![ast_expr_to_expr(right)?, ast_expr_to_expr(left)?],
        }))),
        ast::Expr::AllOp {
            left,
            compare_op,
            right,
        } => {
            let suffix = match compare_op {
                ast::BinaryOperator::Eq => "EQ",
                ast::BinaryOperator::Lt => "LT",
                ast::BinaryOperator::LtEq => "LE",
                ast::BinaryOperator::Gt => "GT",
                ast::BinaryOperator::GtEq => "GE",
                other => {
                    return Err(sql_err(format!(
                        "unsupported quantified comparison: {other}"
                    )));
                }
            };
            Ok(Expr::Function {
                name: format!("ARRAY_ALL_{suffix}"),
                args: vec![ast_expr_to_expr(right)?, ast_expr_to_expr(left)?],
            })
        }

        // `AT TIME ZONE` accepts deterministic UTC/fixed-offset zones and
        // literal IANA region IDs. The executor resolves region rules from its
        // pinned timezone database, never from host-local timezone state.
        ast::Expr::AtTimeZone {
            timestamp,
            time_zone,
        } => {
            let zone = match time_zone.as_ref() {
                ast::Expr::Value(ast::Value::SingleQuotedString(value))
                | ast::Expr::Value(ast::Value::DoubleQuotedString(value)) => value.trim(),
                other => {
                    return Err(sql_err(format!(
                        "AT TIME ZONE requires a literal UTC, fixed-offset, or IANA zone, got {other}"
                    )));
                }
            };
            if let Some(zone_context) = zone.strip_prefix("__KAVEON_TZ_SESSION__") {
                let (session_timezone, target_timezone) = zone_context
                    .split_once("__TARGET__")
                    .ok_or_else(|| sql_err("invalid internal AT TIME ZONE session context"))?;
                if target_timezone.is_empty() || session_timezone.is_empty() {
                    return Err(sql_err("AT TIME ZONE requires non-empty zone identifiers"));
                }
                return Ok(Expr::Function {
                    name: format!(
                        "AT_TIME_ZONE_SESSION__{session_timezone}__TARGET__{target_timezone}"
                    ),
                    args: vec![ast_expr_to_expr(timestamp)?],
                });
            }
            if !is_supported_fixed_timezone(zone) && !is_well_formed_iana_timezone_id(zone) {
                return Err(sql_err(format!(
                    "AT TIME ZONE requires UTC, a fixed offset (+HH:MM/-HH:MM), or an IANA region ID, got '{zone}'"
                )));
            }
            Ok(Expr::Function {
                // Encode the validated zone in the internal function name so
                // empty fragments retain the output timezone metadata.
                name: format!("AT_TIME_ZONE_{zone}"),
                args: vec![ast_expr_to_expr(timestamp)?],
            })
        }

        ast::Expr::TypedString {
            data_type:
                dt @ (ast::DataType::Real
                | ast::DataType::Double
                | ast::DataType::TinyInt(_)
                | ast::DataType::SmallInt(_)
                | ast::DataType::Integer(_)
                | ast::DataType::BigInt(_)),
            value,
        } => Ok(Expr::Cast {
            expr: Box::new(Expr::Literal(ScalarValue::Utf8(value.clone()))),
            data_type: ast_data_type_to_cast_target(dt)?,
        }),

        ast::Expr::TypedString {
            data_type: ast::DataType::Decimal(_) | ast::DataType::Numeric(_),
            value,
        } => Ok(Expr::Literal(parse_decimal_literal(value)?)),

        // Trino UUID literals retain their distinct client-facing type while
        // using canonical text as the Arrow execution representation.
        ast::Expr::TypedString {
            data_type: ast::DataType::Uuid,
            value,
        } => {
            let uuid = uuid::Uuid::parse_str(value)
                .map_err(|_| sql_err(format!("invalid UUID literal: '{value}'")))?;
            Ok(Expr::Function {
                name: "UUID_LITERAL".into(),
                args: vec![Expr::Literal(ScalarValue::Utf8(uuid.to_string()))],
            })
        }

        ast::Expr::TypedString {
            data_type: ast::DataType::Time(_, timezone),
            value,
        } => Ok(Expr::Function {
            // Arrow's Time64 has no timezone field. Keep zoned TIME literals
            // as canonical text so their fixed offset survives execution and
            // Trino wire serialization instead of silently dropping it.
            name: if matches!(
                timezone,
                ast::TimezoneInfo::WithTimeZone | ast::TimezoneInfo::Tz
            ) || time_literal_has_explicit_zone(value)
            {
                "TIME_WITH_TIME_ZONE_LITERAL".into()
            } else {
                "TIME_LITERAL".into()
            },
            args: vec![Expr::Literal(ScalarValue::Utf8(value.clone()))],
        }),

        // A DATE literal is its day number: the Engine's date columns are
        // days since the epoch, so `EventDate >= DATE '2013-07-01'` compares
        // integers with integers.
        ast::Expr::TypedString {
            data_type: ast::DataType::Date,
            value,
        } => {
            let days = parse_date_days(value)
                .ok_or_else(|| sql_err(format!("invalid DATE literal: '{value}'")))?;
            Ok(Expr::Literal(ScalarValue::Int64(days)))
        }
        ast::Expr::TypedString {
            data_type: ast::DataType::Timestamp(_, timezone),
            value,
        } => {
            let timestamp = |text: &str, with_timezone| Expr::Cast {
                expr: Box::new(Expr::Literal(ScalarValue::Utf8(text.into()))),
                data_type: CastTarget::TimestampMicros { with_timezone },
            };
            if let Some((local, zone)) = split_timestamp_zone(value) {
                // Resolve the wall clock in the literal's own zone and retain
                // that same zone as Arrow metadata, independent of the session.
                return Ok(Expr::Function {
                    name: format!("AT_TIME_ZONE_SESSION__{zone}__TARGET__{zone}"),
                    args: vec![timestamp(local, false)],
                });
            }
            Ok(timestamp(
                value,
                matches!(
                    timezone,
                    ast::TimezoneInfo::WithTimeZone | ast::TimezoneInfo::Tz
                ) || timestamp_literal_has_explicit_zone(value),
            ))
        }

        // Trino's typed JSON literal (`JSON '{"key": 1}'`) is equivalent to
        // parsing the UTF-8 payload, while Arrow carries JSON values as text.
        // Keep it on the same validated JSON_PARSE path used by CAST(... AS
        // JSON), so malformed literals fail with the normal JSON error.
        ast::Expr::TypedString {
            data_type: ast::DataType::JSON | ast::DataType::JSONB,
            value,
        } => Ok(Expr::Function {
            name: "JSON_PARSE".into(),
            args: vec![Expr::Literal(ScalarValue::Utf8(value.clone()))],
        }),

        // ── CAST ────────────────────────────────────────────────────────
        ast::Expr::Cast {
            kind,
            expr,
            data_type,
            ..
        } => {
            let inner = ast_expr_to_expr(expr)?;
            if matches!(
                data_type,
                ast::DataType::Time(_, ast::TimezoneInfo::WithTimeZone | ast::TimezoneInfo::Tz)
            ) && matches!(inner, Expr::Literal(ScalarValue::Null))
            {
                return Ok(Expr::Function {
                    name: "TIME_WITH_TIME_ZONE_LITERAL".into(),
                    args: vec![Expr::Cast {
                        expr: Box::new(inner),
                        data_type: CastTarget::Utf8,
                    }],
                });
            }
            // Use the spatial constructor to retain the Arrow geometry tag
            // for a typed NULL without allowing unrelated casts to geometry.
            if matches!(inner, Expr::Literal(ScalarValue::Null))
                && matches!(data_type, ast::DataType::Custom(name, params)
                    if params.is_empty() && name.to_string().eq_ignore_ascii_case("geometry"))
            {
                return Ok(Expr::Function {
                    name: "ST_GEOMETRYFROMTEXT".into(),
                    args: vec![inner],
                });
            }
            if matches!(data_type,ast::DataType::Custom(name,params) if params.is_empty() && name.to_string().eq_ignore_ascii_case("ipaddress"))
            {
                return Ok(Expr::Function {
                    name: if matches!(kind, ast::CastKind::TryCast | ast::CastKind::SafeCast) {
                        "KAVEON_TRY_CAST_IP"
                    } else {
                        "KAVEON_CAST_IP"
                    }
                    .into(),
                    args: vec![inner],
                });
            }
            if matches!(data_type, ast::DataType::Varbinary(None)) {
                // Both casts are lossless for supported text and binary sources.
                return Ok(Expr::Function {
                    name: if is_sketch_result(&inner) {
                        "KAVEON_HLL_BYTES"
                    } else {
                        "KAVEON_CAST_VARBINARY"
                    }
                    .into(),
                    args: vec![inner],
                });
            }
            if matches!(data_type, ast::DataType::Custom(name,params) if params.is_empty() && name.to_string().eq_ignore_ascii_case("number"))
            {
                return Ok(Expr::Function {
                    name: if matches!(kind, ast::CastKind::TryCast | ast::CastKind::SafeCast) {
                        "TRY_CAST_NUMBER"
                    } else {
                        "CAST_NUMBER"
                    }
                    .into(),
                    args: vec![inner],
                });
            }
            if let Some((length, fixed_width)) = sized_text_cast_spec(data_type)? {
                return Ok(Expr::Function {
                    name: format!(
                        "KAVEON_CAST_TEXT_{}_{}",
                        length,
                        if fixed_width { "CHAR" } else { "VARCHAR" }
                    ),
                    args: vec![inner],
                });
            }
            // JSON is represented as validated UTF-8 text in Arrow.  Lower
            // the cast to a dedicated function so invalid documents fail at
            // execution (and TRY_CAST can preserve SQL's NULL-on-error rule)
            // instead of being accepted as arbitrary strings.
            if matches!(data_type, ast::DataType::JSON | ast::DataType::JSONB) {
                return Ok(Expr::Function {
                    name: if matches!(kind, ast::CastKind::TryCast | ast::CastKind::SafeCast) {
                        "TRY_JSON_PARSE".into()
                    } else {
                        "JSON_PARSE".into()
                    },
                    args: vec![inner],
                });
            }
            let target = ast_data_type_to_cast_target(data_type)?;
            if matches!(kind, ast::CastKind::TryCast | ast::CastKind::SafeCast) {
                Ok(Expr::Function {
                    name: format!("TRY_CAST_{}", cast_target_name(target)),
                    args: vec![inner],
                })
            } else {
                Ok(Expr::Cast {
                    expr: Box::new(inner),
                    data_type: target,
                })
            }
        }

        // SQL Server/Fabric's CONVERT/TRY_CONVERT uses the target type
        // before the value (`CONVERT(date, value)`).  Lower the unstyled
        // form into the same typed cast path as CAST so null/error behavior
        // stays identical across dialect spellings.  The bounded DATE styles
        // are normalized for literals and use a typed vectorized runtime
        // function for text columns; character-set conversions remain an
        // explicit boundary.
        ast::Expr::Convert {
            is_try,
            expr,
            data_type,
            charset,
            styles,
            ..
        } => {
            if charset.is_some() {
                return Err(sql_err("CONVERT character-set syntax is unsupported"));
            }
            let data_type = data_type
                .as_ref()
                .ok_or_else(|| sql_err("CONVERT requires a target data type"))?;
            if let Some((length, fixed_width)) = sized_text_cast_spec(data_type)? {
                if !styles.is_empty() {
                    return Err(sql_err("sized text CONVERT does not accept a style code"));
                }
                let inner = ast_expr_to_expr(expr)?;
                return Ok(Expr::Function {
                    name: format!(
                        "KAVEON_CAST_TEXT_{}_{}",
                        length,
                        if fixed_width { "CHAR" } else { "VARCHAR" }
                    ),
                    args: vec![inner],
                });
            }
            let style = if styles.is_empty() {
                None
            } else if styles.len() == 1 {
                match &styles[0] {
                    ast::Expr::Value(ast::Value::Number(value, _)) => Some(
                        value
                            .parse::<u32>()
                            .map_err(|_| sql_err("CONVERT style must be an integer literal"))?,
                    ),
                    _ => {
                        return Err(sql_err("CONVERT style must be an integer literal"));
                    }
                }
            } else {
                return Err(sql_err("CONVERT accepts at most one style code"));
            };
            let inner = if let Some(style) = style {
                if matches!(data_type, ast::DataType::Date)
                    || is_tsql_timestamp_type(data_type)
                    || is_tsql_time_type(data_type)
                {
                    if let ast::Expr::Value(ast::Value::SingleQuotedString(value)) = expr.as_ref() {
                        let normalized = if is_tsql_timestamp_type(data_type) {
                            normalize_tsql_timestamp_literal(value, style)
                        } else if is_tsql_time_type(data_type) {
                            normalize_tsql_time_literal(value, style)
                        } else {
                            normalize_tsql_date_literal(value, style)
                        }
                        .ok_or_else(|| {
                            sql_err(format!(
                                "CONVERT temporal literal is invalid for style {style}"
                            ))
                        })?;
                        Expr::Literal(ScalarValue::Utf8(normalized))
                    } else {
                        return Ok(Expr::Function {
                            name: format!(
                                "{}{}_STYLE_{style}",
                                if *is_try { "TRY_CONVERT_" } else { "CONVERT_" },
                                if is_tsql_timestamp_type(data_type) {
                                    "TIMESTAMP"
                                } else if is_tsql_time_type(data_type) {
                                    "TIME"
                                } else {
                                    "DATE"
                                }
                            ),
                            args: vec![ast_expr_to_expr(expr)?],
                        });
                    }
                } else {
                    return Err(sql_err(
                        "CONVERT styles are currently supported only for DATE or timestamp literals",
                    ));
                }
            } else {
                ast_expr_to_expr(expr)?
            };
            let target = ast_data_type_to_cast_target(data_type)?;
            if matches!(data_type, ast::DataType::JSON | ast::DataType::JSONB) {
                return Ok(Expr::Function {
                    name: if *is_try {
                        "TRY_JSON_PARSE".into()
                    } else {
                        "JSON_PARSE".into()
                    },
                    args: vec![inner],
                });
            }
            if *is_try {
                Ok(Expr::Function {
                    name: format!("TRY_CAST_{}", cast_target_name(target)),
                    args: vec![inner],
                })
            } else if matches!(
                target,
                CastTarget::TimestampMicros {
                    with_timezone: true
                }
            ) {
                Ok(Expr::Function {
                    name: "CONVERT_TIMESTAMP_TZ".into(),
                    args: vec![inner],
                })
            } else {
                Ok(Expr::Cast {
                    expr: Box::new(inner),
                    data_type: target,
                })
            }
        }

        // ── EXTRACT ──────────────────────────────────────────────────────
        ast::Expr::Extract { field, expr, .. } => {
            let date_field = ast_date_field_to_date_field(field)?;
            Ok(Expr::Extract {
                field: date_field,
                expr: Box::new(ast_expr_to_expr(expr)?),
            })
        }

        // ── Subqueries ──────────────────────────────────────────────────
        // IN/EXISTS subqueries are handled at plan level by build_where()
        ast::Expr::InSubquery { .. } => Err(sql_err(
            "IN subquery in this position is not supported; use it in WHERE",
        )),
        ast::Expr::Exists { .. } => Err(sql_err(
            "EXISTS in this position is not supported; use it in WHERE",
        )),
        ast::Expr::Subquery(_) => Err(sql_err("scalar subqueries are not yet supported")),

        ast::Expr::Trim {
            expr,
            trim_where,
            trim_what,
            trim_characters,
        } => {
            let name = match trim_where {
                Some(ast::TrimWhereField::Leading) => "LTRIM",
                Some(ast::TrimWhereField::Trailing) => "RTRIM",
                _ => "TRIM",
            };
            let mut args = vec![ast_expr_to_expr(expr)?];
            if let Some(characters) = trim_characters {
                let [chars] = characters.as_slice() else {
                    return Err(sql_err("TRIM requires a value and one character set"));
                };
                args.push(ast_expr_to_expr(chars)?);
            } else if let Some(chars) = trim_what {
                args.push(ast_expr_to_expr(chars)?);
            }
            lower_text_trim(name, args)
        }

        ast::Expr::Substring {
            expr,
            substring_from,
            substring_for,
            ..
        } => {
            let Some(start) = substring_from else {
                return Err(sql_err("SUBSTRING requires a start position"));
            };
            let mut args = vec![ast_expr_to_expr(expr)?, ast_expr_to_expr(start)?];
            if let Some(length) = substring_for {
                args.push(ast_expr_to_expr(length)?);
            }
            Ok(Expr::Function {
                name: "SUBSTRING".into(),
                args,
            })
        }

        ast::Expr::Position { expr, r#in } => Ok(Expr::Function {
            // SQL syntax is POSITION(needle IN haystack), while the
            // vectorized evaluator receives haystack first.
            name: "POSITION".into(),
            args: vec![ast_expr_to_expr(r#in)?, ast_expr_to_expr(expr)?],
        }),

        ast::Expr::Ceil { expr, field } => lower_ceil_floor("CEILING", expr, field),

        ast::Expr::Floor { expr, field } => lower_ceil_floor("FLOOR", expr, field),

        ast::Expr::Interval(interval) => interval_literal_to_expr(interval.clone()),

        _ => Err(sql_err(format!("unsupported expression: {expr}"))),
    }
}

/// Lower SQL's null-safe comparisons into the existing CASE/null predicate
/// expression model. `IS DISTINCT FROM` is always boolean: two NULLs compare
/// equal, and a NULL compares different from every non-NULL value.
fn null_safe_comparison(left: Expr, right: Expr, not_distinct: bool) -> Expr {
    // Keep this as a first-class evaluator operation.  Rewriting to CASE plus
    // ordinary equality loses nested NULL semantics: for example, Trino
    // considers ARRAY[1, NULL] IS NOT DISTINCT FROM ARRAY[1, NULL] true.
    // Ordinary equality must remain three-valued, while this operation is
    // deliberately two-valued at every nested level.
    Expr::Function {
        name: if not_distinct {
            "KAVEON_IS_NOT_DISTINCT_FROM"
        } else {
            "KAVEON_IS_DISTINCT_FROM"
        }
        .into(),
        args: vec![left, right],
    }
}

fn cast_target_name(target: CastTarget) -> String {
    match target {
        CastTarget::Boolean => "BOOLEAN".into(),
        CastTarget::Int8 => "INT8".into(),
        CastTarget::Int16 => "INT16".into(),
        CastTarget::Int32 => "INT32".into(),
        CastTarget::Int64 => "INT64".into(),
        CastTarget::UInt8 => "UINT8".into(),
        CastTarget::UInt16 => "UINT16".into(),
        CastTarget::UInt32 => "UINT32".into(),
        CastTarget::UInt64 => "UINT64".into(),
        CastTarget::Float32 => "FLOAT32".into(),
        CastTarget::Float64 => "FLOAT64".into(),
        CastTarget::Utf8 => "UTF8".into(),
        CastTarget::Date32 => "DATE32".into(),
        CastTarget::TimeMicros => "TIME".into(),
        CastTarget::TimestampMicros {
            with_timezone: false,
        } => "TIMESTAMP".into(),
        CastTarget::TimestampMicros {
            with_timezone: true,
        } => "TIMESTAMP_TZ".into(),
        CastTarget::Decimal128 { precision, scale } => format!("DECIMAL_{precision}_{scale}"),
        CastTarget::Array(element) => format!("ARRAY({})", cast_target_name((*element).clone())),
        CastTarget::Row(fields) => format!(
            "ROW({})",
            fields
                .into_iter()
                .map(cast_target_name)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        CastTarget::Map { key, value } => {
            format!(
                "MAP({}, {})",
                cast_target_name((*key).clone()),
                cast_target_name((*value).clone())
            )
        }
    }
}

fn is_supported_fixed_timezone(zone: &str) -> bool {
    let zone = zone.trim();
    if zone.eq_ignore_ascii_case("UTC") || zone.eq_ignore_ascii_case("Z") {
        return true;
    }
    let bytes = zone.as_bytes();
    if bytes.len() != 6 || !zone.is_ascii() || !matches!(bytes[0], b'+' | b'-') || bytes[3] != b':'
    {
        return false;
    }
    let hour = zone[1..3].parse::<u8>().ok();
    let minute = zone[4..6].parse::<u8>().ok();
    matches!((hour, minute), (Some(hour), Some(minute)) if hour <= 14 && minute < 60 && (hour < 14 || minute == 0))
}

fn is_well_formed_iana_timezone_id(zone: &str) -> bool {
    let zone = zone.trim();
    zone.contains('/')
        && zone.split('/').all(|part| {
            !part.is_empty()
                && part.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'+' | b'.')
                })
        })
}

/// Keep Trino interval literals as typed runtime expressions. Arrow has
/// physical interval/duration types, so these must not be lowered to an
/// integer or a date-shaped value merely to get through projection.
fn interval_literal_to_expr(interval: ast::Interval) -> Result<Expr> {
    let text = match interval.value.as_ref() {
        ast::Expr::Value(ast::Value::SingleQuotedString(text)) => text.clone(),
        other => {
            return Err(sql_err(format!(
                "INTERVAL value must be a string literal, got {other}"
            )));
        }
    };
    let precision = interval.fractional_seconds_precision.unwrap_or(3);
    if interval.last_field.is_none()
        && interval.leading_precision.is_none()
        && let Some(unit) = &interval.leading_field
    {
        use ast::DateTimeField::*;
        let (name, multiplier) = match unit {
            Year => ("INTERVAL_MONTHS", 12),
            Month => ("INTERVAL_MONTHS", 1),
            Day => ("INTERVAL_MICROS", 86_400_000_000i64),
            Hour => ("INTERVAL_MICROS", 3_600_000_000),
            Minute => ("INTERVAL_MICROS", 60_000_000),
            Second => ("INTERVAL_MICROS", 1_000_000),
            _ => return Err(sql_err(format!("unsupported INTERVAL field: {unit}"))),
        };
        let raw = text.trim();
        let units = if matches!(unit, Second) && raw.contains('.') {
            let (whole, fraction) = raw
                .strip_prefix(['-', '+'])
                .unwrap_or(raw)
                .split_once('.')
                .unwrap();
            if fraction.len() > 6
                || fraction.is_empty()
                || !fraction.bytes().all(|c| c.is_ascii_digit())
                || !whole.bytes().all(|c| c.is_ascii_digit())
            {
                return Err(sql_err("invalid interval seconds"));
            }
            let magnitude = format!("{whole}{fraction:0<6}")
                .parse::<i64>()
                .map_err(|_| sql_err("interval seconds overflow"))?;
            if raw.starts_with('-') {
                -magnitude
            } else {
                magnitude
            }
        } else {
            raw.parse::<i64>()
                .ok()
                .and_then(|v| v.checked_mul(multiplier))
                .ok_or_else(|| sql_err("invalid or overflowing interval literal"))?
        };
        return Ok(Expr::Function {
            name: name.into(),
            args: vec![Expr::Literal(ScalarValue::Int64(units))],
        });
    }
    let (name, max_precision) = match (&interval.leading_field, &interval.last_field) {
        (Some(ast::DateTimeField::Year), Some(ast::DateTimeField::Month)) => {
            if interval.leading_precision.is_some() {
                return Err(sql_err(
                    "YEAR TO MONTH interval does not accept a precision",
                ));
            }
            // sqlparser models an omitted fractional precision as 3 even on
            // non-second intervals, where that metadata is irrelevant.
            ("INTERVAL_YEAR_TO_MONTH_LITERAL", 6)
        }
        (Some(ast::DateTimeField::Day), Some(ast::DateTimeField::Second)) => {
            if interval.leading_precision.is_some() {
                return Err(sql_err(
                    "DAY TO SECOND interval leading precision is unsupported",
                ));
            }
            ("INTERVAL_DAY_TO_SECOND_LITERAL", 6)
        }
        _ => {
            return Err(sql_err(format!(
                "unsupported INTERVAL field range: {interval}"
            )));
        }
    };
    if precision > max_precision {
        return Err(sql_err(format!(
            "INTERVAL fractional seconds precision {precision} exceeds supported precision {max_precision}"
        )));
    }
    Ok(Expr::Function {
        name: name.into(),
        args: vec![
            Expr::Literal(ScalarValue::Utf8(text)),
            Expr::Literal(ScalarValue::Int64(precision as i64)),
        ],
    })
}

/// `date + INTERVAL 'n' DAY` and `date - INTERVAL 'n' DAY` lower to
/// arithmetic on the day number, so any date expression takes a day
/// interval. Month and year intervals shift the calendar, which the Engine
/// evaluates at lowering time against a DATE literal (`DATE '1993-07-01' +
/// INTERVAL '3' MONTH` is the day number of 1993-10-01); a day past the end
/// of the target month clamps to that month's last day, as Trino does.
/// Returns None when neither operand is an interval.
fn interval_arithmetic(
    left: &ast::Expr,
    op: &ast::BinaryOperator,
    right: &ast::Expr,
) -> Result<Option<Expr>> {
    if matches!(op, ast::BinaryOperator::Multiply)
        || matches!(op,ast::BinaryOperator::Custom(s) if s=="*")
    {
        let (interval, factor) = match (left, right) {
            (ast::Expr::Interval(i), e) | (e, ast::Expr::Interval(i)) => (i, e),
            _ => return Ok(None),
        };
        return Ok(Some(Expr::Function {
            name: "INTERVAL_SCALE".into(),
            args: vec![
                interval_literal_to_expr(interval.clone())?,
                ast_expr_to_expr(factor)?,
            ],
        }));
    }
    let (date, interval, negate) = match (left, op, right) {
        (_, ast::BinaryOperator::Plus, ast::Expr::Interval(interval)) => (left, interval, false),
        (_, ast::BinaryOperator::Minus, ast::Expr::Interval(interval)) => (left, interval, true),
        (ast::Expr::Interval(interval), ast::BinaryOperator::Plus, _) => (right, interval, false),
        (ast::Expr::Interval(_), _, _) | (_, _, ast::Expr::Interval(_)) => {
            return Err(sql_err(format!(
                "unsupported INTERVAL arithmetic: {left} {op} {right}"
            )));
        }
        _ => return Ok(None),
    };
    // Preserve the duration type for timestamp arithmetic. The runtime can
    // then handle literal and computed intervals through the same path.
    let timestamp_operand = matches!(
        date,
        ast::Expr::TypedString {
            data_type: ast::DataType::Timestamp(..),
            ..
        } | ast::Expr::Cast {
            data_type: ast::DataType::Timestamp(..),
            ..
        }
    );
    let fractional = matches!(interval.leading_field, Some(ast::DateTimeField::Second))
        && matches!(interval.value.as_ref(), ast::Expr::Value(ast::Value::SingleQuotedString(text) | ast::Value::Number(text, _)) if text.contains('.'));
    if (timestamp_operand || fractional || interval.last_field.is_some())
        && matches!(
            interval.leading_field,
            Some(
                ast::DateTimeField::Day
                    | ast::DateTimeField::Hour
                    | ast::DateTimeField::Minute
                    | ast::DateTimeField::Second
            )
        )
    {
        return Ok(Some(Expr::BinaryOp {
            left: Box::new(ast_expr_to_expr(date)?),
            op: if negate {
                BinaryOp::Minus
            } else {
                BinaryOp::Plus
            },
            right: Box::new(interval_literal_to_expr(interval.clone())?),
        }));
    }
    let text = match interval.value.as_ref() {
        ast::Expr::Value(ast::Value::SingleQuotedString(text)) => text.trim(),
        ast::Expr::Value(ast::Value::Number(text, _)) => text.as_str(),
        other => return Err(sql_err(format!("unsupported INTERVAL value: {other}"))),
    };
    let count: i64 = text
        .parse()
        .map_err(|_| sql_err(format!("invalid INTERVAL value: '{text}'")))?;
    let count = if negate {
        count
            .checked_neg()
            .ok_or_else(|| sql_err("negative INTERVAL value overflows INT64"))?
    } else {
        count
    };
    if interval.last_field.is_some() {
        return Err(sql_err(format!(
            "unsupported INTERVAL field range: {interval}"
        )));
    }
    let date = ast_expr_to_expr(date)?;
    match &interval.leading_field {
        Some(ast::DateTimeField::Day) | Some(ast::DateTimeField::Week(_)) | None => {
            let days = if matches!(interval.leading_field, Some(ast::DateTimeField::Week(_))) {
                count
                    .checked_mul(7)
                    .ok_or_else(|| sql_err("INTERVAL week offset overflows INT64"))?
            } else {
                count
            };
            let arithmetic = Expr::BinaryOp {
                left: Box::new(date.clone()),
                op: BinaryOp::Plus,
                right: Box::new(Expr::Literal(ScalarValue::Int64(days))),
            };
            // DATE literals are represented as day-number integers and keep
            // the compact arithmetic form. Typed DATE/TIMESTAMP columns need
            // a runtime unit-aware operation instead.
            if matches!(&date, Expr::Literal(ScalarValue::Int64(_))) {
                Ok(Some(arithmetic))
            } else {
                Ok(Some(Expr::Function {
                    name: "INTERVAL_ADD_DAYS".into(),
                    args: vec![date, Expr::Literal(ScalarValue::Int64(days))],
                }))
            }
        }
        Some(ast::DateTimeField::Hour)
        | Some(ast::DateTimeField::Minute)
        | Some(ast::DateTimeField::Second) => {
            let multiplier = match interval.leading_field {
                Some(ast::DateTimeField::Hour) => 3_600,
                Some(ast::DateTimeField::Minute) => 60,
                _ => 1,
            };
            let seconds = count
                .checked_mul(multiplier)
                .ok_or_else(|| sql_err("INTERVAL second offset overflows INT64"))?;
            if matches!(&date, Expr::Literal(ScalarValue::Int64(_))) {
                return Err(sql_err(
                    "sub-day INTERVAL arithmetic requires a timestamp operand",
                ));
            }
            Ok(Some(Expr::Function {
                name: "INTERVAL_ADD_SECONDS".into(),
                args: vec![date, Expr::Literal(ScalarValue::Int64(seconds))],
            }))
        }
        Some(ast::DateTimeField::Month)
        | Some(ast::DateTimeField::Quarter)
        | Some(ast::DateTimeField::Year) => {
            let multiplier = match interval.leading_field {
                Some(ast::DateTimeField::Year) => 12,
                Some(ast::DateTimeField::Quarter) => 3,
                _ => 1,
            };
            let months = count
                .checked_mul(multiplier)
                .ok_or_else(|| sql_err("INTERVAL calendar offset overflows INT64"))?;
            if let Expr::Literal(ScalarValue::Int64(days)) = date {
                Ok(Some(Expr::Literal(ScalarValue::Int64(add_months(
                    days, months,
                )))))
            } else {
                Ok(Some(Expr::Function {
                    name: "DATE_ADD_MONTHS".into(),
                    args: vec![date, Expr::Literal(ScalarValue::Int64(months))],
                }))
            }
        }
        Some(other) => Err(sql_err(format!("unsupported INTERVAL field: {other}"))),
    }
}

/// The day number `months` calendar months after the day number `days`;
/// a day past the end of the target month clamps to that month's last day.
fn add_months(days: i64, months: i64) -> i64 {
    let (year, month, day) = civil_from_days(days);
    let total = year * 12 + (month - 1) + months;
    let year = total.div_euclid(12);
    let month = total.rem_euclid(12) + 1;
    let day = day.min(days_in_month(year, month));
    parse_date_days(&format!("{year:04}-{month:02}-{day:02}"))
        .expect("a calendar day within its month is a valid date")
}

/// (year, month, day) for a day number since 1970-01-01, proleptic
/// Gregorian; the inverse of `date_literal_days`.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (if month <= 2 { year + 1 } else { year }, month, day)
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ => {
            if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 {
                29
            } else {
                28
            }
        }
    }
}

// CHAR input stores padding in Arrow. A custom trim set can also expose
// trailing spaces inside the value, so unpad on both sides of the operation.
fn lower_text_trim(name: &str, mut args: Vec<Expr>) -> Result<Expr> {
    let function = match (name, args.len()) {
        (_, 1) => name,
        ("LTRIM", 2) => "TRIM_LEADING_CHARS",
        ("RTRIM", 2) => "TRIM_TRAILING_CHARS",
        ("TRIM", 2) => "TRIM_CHARS",
        _ => return Err(sql_err(format!("{name} requires one or two arguments"))),
    };
    let unpad = |value| Expr::Function {
        name: "TRIM_TRAILING_CHARS".into(),
        args: vec![value, Expr::Literal(ScalarValue::Utf8(" ".into()))],
    };
    let fixed = matches!(&args[0], Expr::Function {name,..} if name.starts_with("KAVEON_CAST_TEXT_") && name.ends_with("_CHAR"));
    if fixed {
        let first = args.remove(0);
        args.insert(0, unpad(first));
    }
    let trimmed = Expr::Function {
        name: function.into(),
        args,
    };
    Ok(if fixed { unpad(trimmed) } else { trimmed })
}

fn ast_data_type_to_cast_target(dt: &ast::DataType) -> Result<CastTarget> {
    match dt {
        ast::DataType::Boolean => Ok(CastTarget::Boolean),
        ast::DataType::TinyInt(_) => Ok(CastTarget::Int8),
        ast::DataType::Int2(_) | ast::DataType::SmallInt(_) => Ok(CastTarget::Int16),
        ast::DataType::Int(_) | ast::DataType::Integer(_) | ast::DataType::Int4(_) => {
            Ok(CastTarget::Int32)
        }
        ast::DataType::BigInt(_) | ast::DataType::Int8(_) => Ok(CastTarget::Int64),
        ast::DataType::UnsignedBigInt(_) | ast::DataType::UInt64 => Ok(CastTarget::UInt64),
        ast::DataType::UnsignedInt(_)
        | ast::DataType::UnsignedInteger(_)
        | ast::DataType::UInt32 => Ok(CastTarget::UInt32),
        ast::DataType::UnsignedTinyInt(_) | ast::DataType::UInt8 => Ok(CastTarget::UInt8),
        ast::DataType::UnsignedSmallInt(_) | ast::DataType::UInt16 => {
            Ok(CastTarget::UInt16)
        }
        ast::DataType::Float(_)
        | ast::DataType::Double
        | ast::DataType::DoublePrecision
        | ast::DataType::Float8 => Ok(CastTarget::Float64),
        ast::DataType::Real => Ok(CastTarget::Float32),
        ast::DataType::Varchar(_)
        | ast::DataType::Nvarchar(_)
        | ast::DataType::Text
        | ast::DataType::String(_)
        | ast::DataType::Char(_)
        | ast::DataType::CharVarying(_)
        // Arrow has no JSON scalar type.  Kaveon carries JSON as UTF-8 JSON
        // text, which is also the representation consumed by the JSON_*()
        // functions.  Keeping JSON textual preserves exact bytes and avoids
        // silently inventing a binary encoding at the SQL boundary.
        | ast::DataType::JSON
        | ast::DataType::JSONB => Ok(CastTarget::Utf8),
        ast::DataType::Date => Ok(CastTarget::Date32),
        ast::DataType::Time(_, _) => Ok(CastTarget::TimeMicros),
        ast::DataType::Datetime(_) => Ok(CastTarget::TimestampMicros {
            with_timezone: false,
        }),
        ast::DataType::Timestamp(_, timezone) => Ok(CastTarget::TimestampMicros {
            with_timezone: matches!(
                timezone,
                ast::TimezoneInfo::WithTimeZone | ast::TimezoneInfo::Tz
            ),
        }),
        ast::DataType::Decimal(info) | ast::DataType::Numeric(info) => {
            let (p, s) = match info {
                ast::ExactNumberInfo::PrecisionAndScale(p, s) => {
                    let precision = u8::try_from(*p)
                        .map_err(|_| sql_err("DECIMAL precision must be between 1 and 38"))?;
                    let scale = i8::try_from(*s)
                        .map_err(|_| sql_err("DECIMAL scale must be between 0 and precision"))?;
                    (precision, scale)
                }
                ast::ExactNumberInfo::Precision(p) => (
                    u8::try_from(*p)
                        .map_err(|_| sql_err("DECIMAL precision must be between 1 and 38"))?,
                    0,
                ),
                ast::ExactNumberInfo::None => (38, 10),
            };
            if !(1..=38).contains(&p) {
                return Err(sql_err("DECIMAL precision must be between 1 and 38"));
            }
            if s < 0 || s as u8 > p {
                return Err(sql_err("DECIMAL scale must be between 0 and precision"));
            }
            Ok(CastTarget::Decimal128 {
                precision: p,
                scale: s,
            })
        }
        ast::DataType::Array(element) => {
            let element = match element {
                ast::ArrayElemTypeDef::AngleBracket(element)
                | ast::ArrayElemTypeDef::Parenthesis(element)
                | ast::ArrayElemTypeDef::SquareBracket(element, None) => element,
                ast::ArrayElemTypeDef::None => {
                    return Err(sql_err("ARRAY cast requires an element type"));
                }
                ast::ArrayElemTypeDef::SquareBracket(_, Some(_)) => {
                    return Err(sql_err("sized ARRAY casts are not supported"));
                }
            };
            Ok(CastTarget::Array(Box::new(
                ast_data_type_to_cast_target(element)?,
            )))
        }
        ast::DataType::Custom(name,args) if name.to_string().eq_ignore_ascii_case("ROW") && !args.is_empty()=>Ok(CastTarget::Row(args.iter().map(|s|custom_cast_target(s)).collect::<Result<_>>()?)),
        ast::DataType::Map(key, value) => Ok(CastTarget::Map {
            key: Box::new(ast_data_type_to_cast_target(key)?),
            value: Box::new(ast_data_type_to_cast_target(value)?),
        }),
        ast::DataType::Custom(name, args)
            if name.to_string().eq_ignore_ascii_case("MAP") && args.len() == 2 =>
        {
            Ok(CastTarget::Map {
                key: Box::new(custom_cast_target(&args[0])?),
                value: Box::new(custom_cast_target(&args[1])?),
            })
        }
        ast::DataType::Custom(name, args)
            if args.is_empty() && is_tsql_timestamp_name(&name.to_string()) =>
        {
            Ok(CastTarget::TimestampMicros {
                with_timezone: name.to_string().eq_ignore_ascii_case("DATETIMEOFFSET"),
            })
        }
        other => Err(sql_err(format!("unsupported CAST target type: {other}"))),
    }
}

/// Return the bounded text-cast contract for SQL Server/Fabric text types.
/// Kaveon deliberately uses Unicode scalar length rather than pretending to
/// emulate a server-specific code page.  Fixed-width CHAR is padded with
/// U+0020 after truncation; VARCHAR/NVARCHAR are only truncated.
fn sized_text_cast_spec(dt: &ast::DataType) -> Result<Option<(usize, bool)>> {
    let (length, fixed_width) = match dt {
        ast::DataType::Varchar(length)
        | ast::DataType::Nvarchar(length)
        | ast::DataType::CharVarying(length) => (
            match length.as_ref() {
                Some(ast::CharacterLength::IntegerLength { length, .. }) => Some(*length),
                Some(ast::CharacterLength::Max) | None => None,
            },
            false,
        ),
        ast::DataType::String(length) => (length.as_ref().copied(), false),
        ast::DataType::Char(length) => (
            match length.as_ref() {
                Some(ast::CharacterLength::IntegerLength { length, .. }) => Some(*length),
                Some(ast::CharacterLength::Max) | None => None,
            },
            true,
        ),
        _ => return Ok(None),
    };
    let Some(length) = length else {
        return Ok(None);
    };
    let length = usize::try_from(length)
        .map_err(|_| sql_err("sized text cast length exceeds the supported bound"))?;
    if length > 1_000_000 {
        return Err(sql_err(
            "sized text cast length must be at most 1000000 Unicode scalars",
        ));
    }
    Ok(Some((length, fixed_width)))
}

fn is_tsql_timestamp_type(dt: &ast::DataType) -> bool {
    matches!(
        dt,
        ast::DataType::Datetime(_) | ast::DataType::Timestamp(..)
    ) || matches!(dt, ast::DataType::Custom(name, args) if args.is_empty() && is_tsql_timestamp_name(&name.to_string()))
}

fn is_tsql_time_type(dt: &ast::DataType) -> bool {
    matches!(dt, ast::DataType::Time(_, _))
        || matches!(dt, ast::DataType::Custom(name, args) if args.is_empty() && name.to_string().trim().eq_ignore_ascii_case("TIME"))
}

fn is_tsql_timestamp_name(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_uppercase().as_str(),
        "DATETIME" | "DATETIME2" | "SMALLDATETIME" | "DATETIMEOFFSET"
    )
}

fn custom_cast_target(name: &str) -> Result<CastTarget> {
    match name.trim().to_ascii_uppercase().as_str() {
        "BOOLEAN" | "BOOL" => Ok(CastTarget::Boolean),
        "TINYINT" | "INT8" => Ok(CastTarget::Int8),
        "SMALLINT" | "INT2" => Ok(CastTarget::Int16),
        "INTEGER" | "INT" | "INT4" => Ok(CastTarget::Int32),
        "BIGINT" | "INT8SIGNED" => Ok(CastTarget::Int64),
        "REAL" => Ok(CastTarget::Float32),
        "FLOAT" | "DOUBLE" | "DOUBLE PRECISION" => Ok(CastTarget::Float64),
        "VARCHAR" | "TEXT" | "STRING" => Ok(CastTarget::Utf8),
        "DATE" => Ok(CastTarget::Date32),
        "TIME" => Ok(CastTarget::TimeMicros),
        "TIMESTAMP" => Ok(CastTarget::TimestampMicros {
            with_timezone: false,
        }),
        "TIMESTAMP WITH TIME ZONE" | "TIMESTAMPTZ" => Ok(CastTarget::TimestampMicros {
            with_timezone: true,
        }),
        other => Err(sql_err(format!(
            "unsupported MAP cast member type: {other}"
        ))),
    }
}

fn ast_value_to_expr(value: &ast::Value) -> Result<Expr> {
    match value {
        ast::Value::Number(n, _) => {
            let integer_digits = n.trim_start_matches(['+', '-']);
            if let Ok(i) = n.parse::<i64>() {
                Ok(Expr::Literal(ScalarValue::Int64(i)))
            } else if n.contains('.') {
                let (int_part, frac_part) = n.split_once('.').unwrap();
                let scale = frac_part.len() as i8;
                let combined = format!("{int_part}{frac_part}");
                if let Ok(v) = combined.parse::<i128>() {
                    let precision = n.replace(['-', '.'], "").len() as u8;
                    let precision = precision.max(scale as u8 + 1);
                    Ok(Expr::Literal(ScalarValue::Decimal128 {
                        value: v,
                        precision: precision.min(38),
                        scale,
                    }))
                } else if let Ok(f) = n.parse::<f64>() {
                    Ok(Expr::Literal(ScalarValue::Float64(f)))
                } else {
                    Err(sql_err(format!("invalid number: {n}")))
                }
            } else if !integer_digits.is_empty()
                && integer_digits.len() <= 38
                && integer_digits.bytes().all(|byte| byte.is_ascii_digit())
            {
                // Preserve integral literals wider than BIGINT as exact
                // Decimal128 values. Parsing them as f64 loses integer bits
                // before an explicit cast (for example UINT64's maximum).
                parse_decimal_literal(n).map(Expr::Literal)
            } else if let Ok(f) = n.parse::<f64>() {
                Ok(Expr::Literal(ScalarValue::Float64(f)))
            } else {
                Err(sql_err(format!("invalid number: {n}")))
            }
        }
        ast::Value::SingleQuotedString(s) | ast::Value::DoubleQuotedString(s) => {
            Ok(Expr::Literal(ScalarValue::Utf8(s.clone())))
        }
        ast::Value::HexStringLiteral(hex) => Ok(Expr::Function {
            name: "FROM_HEX".into(),
            args: vec![Expr::Literal(ScalarValue::Utf8(
                hex.split_whitespace().collect(),
            ))],
        }),
        ast::Value::Boolean(b) => Ok(Expr::Literal(ScalarValue::Bool(*b))),
        ast::Value::Null => Ok(Expr::Literal(ScalarValue::Null)),
        ast::Value::Placeholder(name) => Err(sql_err(format!(
            "prepared parameter '{name}' is not supported; bind values before submitting SQL"
        ))),
        _ => Err(sql_err(format!("unsupported value: {value}"))),
    }
}

fn parse_decimal_literal(text: &str) -> Result<ScalarValue> {
    let text = text.trim();
    let unsigned = text
        .strip_prefix('+')
        .or_else(|| text.strip_prefix('-'))
        .unwrap_or(text);
    let (whole, fraction) = unsigned.split_once('.').unwrap_or((unsigned, ""));
    if whole.is_empty() && fraction.is_empty()
        || !whole.chars().all(|c| c.is_ascii_digit())
        || !fraction.chars().all(|c| c.is_ascii_digit())
    {
        return Err(sql_err(format!("invalid DECIMAL literal: '{text}'")));
    }
    let scale =
        i8::try_from(fraction.len()).map_err(|_| sql_err("DECIMAL literal scale is too large"))?;
    let digits = format!("{whole}{fraction}");
    let magnitude = digits
        .parse::<i128>()
        .map_err(|_| sql_err(format!("DECIMAL literal is out of range: '{text}'")))?;
    let value = if text.starts_with('-') {
        magnitude
            .checked_neg()
            .ok_or_else(|| sql_err(format!("DECIMAL literal is out of range: '{text}'")))?
    } else {
        magnitude
    };
    let precision = u8::try_from(digits.trim_start_matches('0').len().max(1))
        .unwrap_or(38)
        .min(38);
    Ok(ScalarValue::Decimal128 {
        value,
        precision: precision.max(scale.max(0) as u8 + 1),
        scale,
    })
}

fn ast_binop_to_binop(op: &ast::BinaryOperator) -> Option<BinaryOp> {
    match op {
        ast::BinaryOperator::Eq => Some(BinaryOp::Eq),
        ast::BinaryOperator::NotEq => Some(BinaryOp::Ne),
        ast::BinaryOperator::Lt => Some(BinaryOp::Lt),
        ast::BinaryOperator::LtEq => Some(BinaryOp::Le),
        ast::BinaryOperator::Gt => Some(BinaryOp::Gt),
        ast::BinaryOperator::GtEq => Some(BinaryOp::Ge),
        ast::BinaryOperator::Plus => Some(BinaryOp::Plus),
        ast::BinaryOperator::Minus => Some(BinaryOp::Minus),
        ast::BinaryOperator::Multiply => Some(BinaryOp::Multiply),
        ast::BinaryOperator::Custom(symbol) if symbol == "*" => Some(BinaryOp::TrinoMultiply),
        ast::BinaryOperator::Divide => Some(BinaryOp::Divide),
        ast::BinaryOperator::Modulo => Some(BinaryOp::Modulo),
        ast::BinaryOperator::StringConcat => Some(BinaryOp::StringConcat),
        _ => None,
    }
}

fn lower_ceil_floor(
    function_name: &str,
    expr: &ast::Expr,
    field: &ast::CeilFloorKind,
) -> Result<Expr> {
    match field {
        ast::CeilFloorKind::DateTimeField(ast::DateTimeField::NoDateTime) => {}
        ast::CeilFloorKind::DateTimeField(_) => {
            return Err(sql_err(
                "CEILING/FLOOR datetime units are outside the bounded numeric contract",
            ));
        }
        ast::CeilFloorKind::Scale(scale) if !matches!(scale, ast::Value::Number(value, _) if value == "0") =>
        {
            return Err(sql_err(
                "CEILING/FLOOR accepts only the default numeric scale",
            ));
        }
        ast::CeilFloorKind::Scale(_) => {}
    }
    Ok(Expr::Function {
        name: function_name.into(),
        args: vec![ast_expr_to_expr(expr)?],
    })
}

/// Arrow carries one zone per column. Resolve literal offsets before
/// evaluating an empty batch for the output schema.
fn literal_timestamp_zone(text: &str, pattern: Option<&str>) -> Option<String> {
    let text = text.trim();
    if pattern.is_some_and(|p| p.ends_with("ZZZ")) {
        let zone = text.split_whitespace().next_back()?;
        return (is_well_formed_iana_timezone_id(zone) || is_supported_fixed_timezone(zone))
            .then(|| zone.to_owned());
    }
    if pattern.is_some_and(|p| !p.ends_with('Z')) {
        return None;
    }
    let time = text.split_once(['T', ' '])?.1;
    if time.ends_with(['Z', 'z']) {
        return Some("UTC".into());
    }
    let offset = &time[time.rfind(['+', '-'])?..];
    if !offset.is_ascii() {
        return None;
    }
    let zone = match offset.len() {
        3 => format!("{offset}:00"),
        5 => format!("{}:{}", &offset[..3], &offset[3..]),
        _ => offset.to_owned(),
    };
    is_supported_fixed_timezone(&zone).then_some(zone)
}
fn epoch_offset(hours: &Expr, minutes: &Expr) -> Result<String> {
    // The integer binder wraps signed literals in an INTEGER cast.
    let component = |value: &Expr| {
        let literal = match value {
            Expr::Cast {
                expr,
                data_type: CastTarget::Int32,
            } => expr.as_ref(),
            other => other,
        };
        match literal {
            Expr::Literal(ScalarValue::Int64(n)) => Ok(*n),
            _ => Err(sql_err(
                "FROM_UNIXTIME requires literal integer hours and minutes",
            )),
        }
    };
    let hours = component(hours)?;
    let minutes = component(minutes)?;
    if !(-14..=14).contains(&hours) || !(-59..=59).contains(&minutes) {
        return Err(sql_err("FROM_UNIXTIME offset is out of range"));
    }
    let total = hours * 60 + minutes;
    if total.abs() > 14 * 60 {
        return Err(sql_err("FROM_UNIXTIME offset exceeds 14 hours"));
    }
    if total == 0 {
        return Ok("UTC".into());
    }
    let sign = if total < 0 { '-' } else { '+' };
    Ok(format!(
        "{sign}{:02}:{:02}",
        total.abs() / 60,
        total.abs() % 60
    ))
}

// Keep opaque sketch operations distinct from VARCHAR and array operations
// before aggregate expressions are replaced by physical column references.
fn is_sketch_result(expr: &Expr) -> bool {
    matches!(expr,Expr::Function{name,..} if matches!(name.as_str(),"APPROX_SET"|"EMPTY_APPROX_SET"|"MERGE"))
}

fn is_ip_result(expr: &Expr) -> bool {
    matches!(expr,Expr::Function{name,..} if matches!(name.as_str(),"IPADDRESS_LITERAL"|"KAVEON_CAST_IP"|"KAVEON_TRY_CAST_IP"))
}

#[derive(Clone, Copy, PartialEq)]
enum OpaqueType {
    ObjectId,
    Uuid,
    Sketch,
    ZonedTime,
    Color,
    Ip,
}

pub fn color_expression(input: &LogicalPlan, expr: &Expr) -> bool {
    opaque_expression(input, expr, OpaqueType::Color)
}

pub fn object_id_expression(input: &LogicalPlan, expr: &Expr) -> bool {
    opaque_expression(input, expr, OpaqueType::ObjectId)
}
pub fn uuid_expression(input: &LogicalPlan, expr: &Expr) -> bool {
    opaque_expression(input, expr, OpaqueType::Uuid)
}
pub fn ip_expression(input: &LogicalPlan, expr: &Expr) -> bool {
    opaque_expression(input, expr, OpaqueType::Ip)
}

// Resolve a logical type through aliases without inspecting encoded values.
// A VARCHAR with the same bytes must never gain sketch semantics.
pub fn sketch_expression(input: &LogicalPlan, expr: &Expr) -> bool {
    opaque_expression(input, expr, OpaqueType::Sketch)
}
fn opaque_expression(input: &LogicalPlan, expr: &Expr, kind: OpaqueType) -> bool {
    match expr {
        Expr::Alias { expr, .. } => opaque_expression(input, expr, kind),
        Expr::Column(name) => opaque_column(input, name, kind),
        Expr::Case {
            when_then,
            else_expr,
            ..
        } if matches!(else_expr.as_deref(), Some(Expr::Literal(ScalarValue::Null)))
            && !when_then.is_empty() =>
        {
            when_then
                .iter()
                .all(|(_, v)| opaque_expression(input, v, kind))
        }
        _ => match kind {
            OpaqueType::ZonedTime => {
                matches!(expr,Expr::Function{name,..} if name=="TIME_WITH_TIME_ZONE_LITERAL")
            }
            OpaqueType::Color => {
                matches!(expr,Expr::Function{name,..} if matches!(name.as_str(),"COLOR"|"RGB"))
            }
            OpaqueType::Ip => is_ip_result(expr),
            OpaqueType::ObjectId => {
                matches!(expr,Expr::Function{name,..} if matches!(name.as_str(),"OBJECTID"|"TIMESTAMP_OBJECTID"))
            }
            OpaqueType::Uuid => {
                matches!(expr,Expr::Function{name,..} if matches!(name.as_str(),"UUID"|"UUID_LITERAL"))
            }
            OpaqueType::Sketch => is_sketch_result(expr),
        },
    }
}

fn opaque_column(plan: &LogicalPlan, column: &str, kind: OpaqueType) -> bool {
    let bare = |name: &str| {
        name.rsplit('.')
            .next()
            .unwrap_or(name)
            .eq_ignore_ascii_case(column.rsplit('.').next().unwrap_or(column))
    };
    match plan {
        LogicalPlan::Unnest {
            expressions,
            columns,
            ..
        } if matches!(kind, OpaqueType::ZonedTime | OpaqueType::Color)
            && expressions.len() == columns.len() =>
        {
            let mut matches = columns
                .iter()
                .zip(expressions)
                .filter(|(name, _)| bare(name));
            let Some((_, Expr::Function { name, args })) = matches.next() else {
                return false;
            };
            if name != "ARRAY" || matches.next().is_some() {
                return false;
            }
            let mut typed = false;
            for value in args {
                if matches!(value, Expr::Literal(ScalarValue::Null)) {
                    continue;
                }
                if expression_contains_column(value) || !opaque_expression(plan, value, kind) {
                    return false;
                }
                typed = true;
            }
            typed
        }
        LogicalPlan::Project { input, columns } => {
            let mut matching = columns.iter().filter(|expr| match expr {
                Expr::Column(name) | Expr::Alias { name, .. } => bare(name),
                _ => false,
            });
            matching.next().is_some_and(|expr| {
                matching.next().is_none() && opaque_expression(input, expr, kind)
            })
        }
        LogicalPlan::Aggregate {
            input,
            group_by,
            aggregates,
        } => {
            // A grouping key retains its logical type even when the physical
            // representation is shared with ordinary binary or text columns.
            let mut keys = group_by.iter().filter(
                |expr| matches!(expr, Expr::Column(name)|Expr::Alias{name,..} if bare(name)),
            );
            if let Some(key) = keys.next() {
                return keys.next().is_none()
                    && !aggregates.iter().any(|a| bare(&a.output_name()))
                    && opaque_expression(input, key, kind);
            }
            kind == OpaqueType::Sketch
                && aggregates.iter().any(|a| {
                    matches!(a, AggregateExpr::ApproxSet(_) | AggregateExpr::MergeHll(_))
                        && bare(&a.output_name())
                })
        }
        LogicalPlan::Filter { input, .. }
        | LogicalPlan::Sort { input, .. }
        | LogicalPlan::Limit { input, .. }
        | LogicalPlan::Offset { input, .. }
        | LogicalPlan::Distinct { input } => opaque_column(input, column, kind),
        _ => false,
    }
}

fn bind_opaque_operations(input: &LogicalPlan, expr: &mut Expr) -> Result<()> {
    if let Expr::Cast {
        expr: inner,
        data_type: CastTarget::Utf8,
    } = expr
        && object_id_expression(input, inner)
    {
        *expr = Expr::Function {
            name: "KAVEON_OBJECTID_TEXT".into(),
            args: vec![*inner.clone()],
        };
    }
    match expr {
        Expr::Alias { expr, .. } | Expr::Cast { expr, .. } => bind_opaque_operations(input, expr)?,
        Expr::And(left, right) | Expr::Or(left, right) | Expr::BinaryOp { left, right, .. } => {
            bind_opaque_operations(input, left)?;
            bind_opaque_operations(input, right)?;
        }
        Expr::Function { name, args } => {
            // The physical text encoding does not give a VARCHAR color semantics.
            let colors = match (name.as_str(), args.len()) {
                ("COLOR", 3 | 5) | ("BAR", 4) => 2,
                ("RENDER", 2) => 1,
                _ => 0,
            };
            for value in args.iter().rev().take(colors) {
                if !matches!(value, Expr::Literal(ScalarValue::Null))
                    && !color_expression(input, value)
                {
                    return Err(KaveonError::FunctionNotFound(
                        "expected a COLOR argument".into(),
                    ));
                }
            }
            if matches!(name.as_str(), "TIMEZONE" | "__KAVEON_SESSION_TIMEZONE")
                && let Some(arg) = args.first()
                && opaque_expression(input, arg, OpaqueType::ZonedTime)
            {
                *name = "__KAVEON_TIME_OFFSET".into();
                args.truncate(1);
            }
            if matches!(name.as_str(), "CONTAINS" | "KAVEON_TYPED_CONTAINS")
                && let [_, addr] = args.as_slice()
                && ip_expression(input, addr)
            {
                *name = "KAVEON_NETWORK_CONTAINS".into();
            }
            if matches!(name.as_str(), "CARDINALITY" | "KAVEON_CAST_VARBINARY")
                && let [arg] = args.as_slice()
                && sketch_expression(input, arg)
            {
                *name = if name == "CARDINALITY" {
                    "KAVEON_HLL_CARDINALITY"
                } else {
                    "KAVEON_HLL_BYTES"
                }
                .into();
            }
            if name != "__KAVEON_LAMBDA" {
                for arg in args {
                    bind_opaque_operations(input, arg)?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn ast_function_to_expr(func: &ast::Function) -> Result<Expr> {
    let written_name = func.name.to_string().to_uppercase();
    let mut name = canonical_function_name(func);
    let is_count_if = name == "COUNT_IF";
    let is_json_object = name == "JSON_OBJECT";
    let is_json_array = name == "JSON_ARRAY";
    if name == "MAP" {
        // MAP is lowered as a regular function. The executor validates that
        // both arguments are list values with matching offsets.
    }
    let mut json_object_absent_on_null = false;
    let mut args: Vec<Expr> = match &func.args {
        ast::FunctionArguments::List(arg_list) => {
            if is_json_object || is_json_array {
                for clause in &arg_list.clauses {
                    if matches!(
                        clause,
                        ast::FunctionArgumentClause::JsonNullClause(
                            ast::JsonNullClause::AbsentOnNull
                        )
                    ) {
                        json_object_absent_on_null = true;
                    }
                }
            }
            let mut lowered = Vec::new();
            for (arg_index, arg) in arg_list.args.iter().enumerate() {
                match arg {
                    ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(e)) => {
                        lowered.push(
                            if matches!(
                                name.as_str(),
                                "DATE_PART_SCALAR" | "DATE_TRUNC" | "SEQUENCE" | "TYPEOF"
                            ) && matches!(
                                e,
                                ast::Expr::TypedString {
                                    data_type: ast::DataType::Date,
                                    ..
                                }
                            ) {
                                Expr::Cast {
                                    expr: Box::new(ast_expr_to_expr(e)?),
                                    data_type: CastTarget::Date32,
                                }
                            } else if written_name == "NORMALIZE" && arg_index == 1 {
                                let ast::Expr::Identifier(form) = e else {
                                    return Err(sql_err(
                                        "NORMALIZE expects NFC, NFD, NFKC or NFKD",
                                    ));
                                };
                                if form.quote_style.is_some()
                                    || !matches!(
                                        form.value.to_ascii_uppercase().as_str(),
                                        "NFC" | "NFD" | "NFKC" | "NFKD"
                                    )
                                {
                                    return Err(sql_err(
                                        "NORMALIZE expects NFC, NFD, NFKC or NFKD",
                                    ));
                                }
                                Expr::Literal(ScalarValue::Utf8(form.value.clone()))
                            } else if written_name == "ISJSON" && arg_index == 1 {
                                // SQL Server spells the optional JSON type
                                // constraint as an identifier. Keep it literal so
                                // it cannot accidentally bind to a table column.
                                match e {
                                    ast::Expr::Identifier(identifier) => {
                                        Expr::Literal(ScalarValue::Utf8(identifier.value.clone()))
                                    }
                                    _ => ast_expr_to_expr(e)?,
                                }
                            } else if written_name == "FORMAT" && arg_index == 0 {
                                // Keep typed DATE projections as Date32 rather
                                // than the compact Int64 day representation used
                                // by storage predicates. This makes FORMAT's
                                // temporal contract distinct from numeric input.
                                ast_projection_expr_to_expr(e)?
                            } else {
                                ast_expr_to_expr(e)?
                            },
                        );
                    }
                    ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Wildcard) => {
                        lowered.push(Expr::Star);
                    }
                    ast::FunctionArg::ExprNamed { name, arg, .. } if is_json_object => {
                        lowered.push(ast_expr_to_expr(name)?);
                        match arg {
                            ast::FunctionArgExpr::Expr(e) => lowered.push(ast_expr_to_expr(e)?),
                            ast::FunctionArgExpr::Wildcard => lowered.push(Expr::Star),
                            _ => {
                                return Err(sql_err(format!(
                                    "unsupported JSON_OBJECT value argument: {arg}"
                                )));
                            }
                        }
                    }
                    ast::FunctionArg::Named { name, arg, .. } if is_json_object => {
                        lowered.push(Expr::Literal(ScalarValue::Utf8(name.value.clone())));
                        match arg {
                            ast::FunctionArgExpr::Expr(e) => lowered.push(ast_expr_to_expr(e)?),
                            ast::FunctionArgExpr::Wildcard => lowered.push(Expr::Star),
                            _ => {
                                return Err(sql_err(format!(
                                    "unsupported JSON_OBJECT value argument: {arg}"
                                )));
                            }
                        }
                    }
                    _ => return Err(sql_err(format!("unsupported function argument: {arg}"))),
                }
            }
            lowered
        }
        ast::FunctionArguments::None => Vec::new(),
        _ => return Err(sql_err(format!("unsupported function arguments in {name}"))),
    };

    // Use the original spelling because canonical_function_name uppercases
    // identifiers, including the case-sensitive IANA zone embedded by the session binder.
    if let [identifier] = func.name.0.as_slice() {
        let original = &identifier.value;
        for prefix in ["__KAVEON_ISO_MS_", "__KAVEON_ISO_NS_", "__KAVEON_PARSE_DT_"] {
            if let Some(session) = original.strip_prefix(prefix) {
                let pattern = match (prefix, args.as_slice()) {
                    ("__KAVEON_PARSE_DT_", [_, Expr::Literal(ScalarValue::Utf8(fmt))]) => {
                        Some(fmt.as_str())
                    }
                    ("__KAVEON_PARSE_DT_", _) => {
                        return Err(sql_err("PARSE_DATETIME requires a literal format"));
                    }
                    (_, [_]) => None,
                    _ => return Err(sql_err("ISO timestamp parser expects one string")),
                };
                let zone = match &args[0] {
                    Expr::Literal(ScalarValue::Utf8(text)) => literal_timestamp_zone(text, pattern),
                    _ => None,
                }
                .unwrap_or_else(|| session.to_owned());
                return Ok(Expr::Function {
                    name: format!("{prefix}{zone}"),
                    args,
                });
            }
        }
        if let Some(session) = original.strip_prefix("__KAVEON_EPOCH_MS_") {
            let zone = match args.as_slice() {
                [_] => session.to_owned(),
                [_, Expr::Literal(ScalarValue::Utf8(zone))] if !zone.is_empty() => zone.clone(),
                [_, hours, minutes] => epoch_offset(hours, minutes)?,
                _ => {
                    return Err(sql_err(
                        "FROM_UNIXTIME expects seconds and optionally a literal zone or literal hours and minutes",
                    ));
                }
            };
            args.truncate(1);
            return Ok(Expr::Function {
                name: format!("__KAVEON_EPOCH_MS_{zone}"),
                args,
            });
        }
        if let Some(zone) = original.strip_prefix("__KAVEON_SESSION_TIMEZONE_") {
            if args.len() != 1 {
                return Err(KaveonError::FunctionNotFound(
                    "timezone requires one temporal argument".into(),
                ));
            }
            // All workers use the same instant when resolving the session offset.
            args.push(Expr::Literal(ScalarValue::Utf8(zone.to_owned())));
            args.push(Expr::Literal(ScalarValue::Int64(planning_now_micros())));
            return Ok(Expr::Function {
                name: "__KAVEON_SESSION_TIMEZONE".into(),
                args,
            });
        }
        if original.starts_with("__KAVEON_CURRENT_ZONE_")
            || original.starts_with("__KAVEON_EPOCH_NS_")
        {
            if original.starts_with("__KAVEON_CURRENT_ZONE_") && !args.is_empty() {
                return Err(sql_err("CURRENT_TIMEZONE expects no arguments"));
            }
            if original.starts_with("__KAVEON_EPOCH_NS_") && args.len() != 1 {
                return Err(sql_err("FROM_UNIXTIME_NANOS expects one argument"));
            }
            return Ok(Expr::Function {
                name: original.clone(),
                args,
            });
        }
    }

    match name.as_str() {
        "FROM_UTF8" if !(1..=2).contains(&args.len()) => {
            return Err(sql_err(
                "FROM_UTF8 expects bytes and an optional replacement",
            ));
        }
        "TO_BIG_ENDIAN_32" | "TO_BIG_ENDIAN_64" | "TO_IEEE754_32" | "TO_IEEE754_64"
        | "FROM_BIG_ENDIAN_32" | "FROM_BIG_ENDIAN_64" | "FROM_IEEE754_32" | "FROM_IEEE754_64"
            if args.len() != 1 =>
        {
            return Err(sql_err(format!("{name} expects one argument")));
        }
        _ => {}
    }

    // Adding a day-to-second duration promotes timestamp precision to at
    // least 3, even when the resulting instant is a whole second.
    if name == "TIMESTAMP_OBJECTID"
        && let [arg] = args.as_slice()
    {
        let adds_duration = match arg {
            Expr::Function { name, .. } => {
                matches!(name.as_str(), "INTERVAL_ADD_DAYS" | "INTERVAL_ADD_SECONDS")
            }
            Expr::BinaryOp {
                left,
                op: BinaryOp::Plus | BinaryOp::Minus,
                right,
            } => [left, right].iter().any(|item| match item.as_ref() {
                Expr::Function { name, .. } => matches!(
                    name.as_str(),
                    "INTERVAL_MICROS" | "INTERVAL_DAY_TO_SECOND_LITERAL" | "INTERVAL_SCALE"
                ),
                _ => false,
            }),
            _ => false,
        };
        if adds_duration {
            return Err(KaveonError::FunctionNotFound(
                "TIMESTAMP_OBJECTID requires timestamp(0)".into(),
            ));
        }
    }
    if name == "TIMESTAMP_OBJECTID"
        && let [arg] = args.as_slice()
        && let Expr::Cast {
            expr,
            data_type: CastTarget::TimestampMicros { .. },
        } = (match arg {
            Expr::Function { name, args }
                if name.starts_with("AT_TIME_ZONE_SESSION__") && args.len() == 1 =>
            {
                &args[0]
            }
            _ => arg,
        })
        && matches!(expr.as_ref(),Expr::Literal(ScalarValue::Utf8(text)) if text.contains('.'))
    {
        return Err(KaveonError::FunctionNotFound(
            "TIMESTAMP_OBJECTID requires timestamp(0)".into(),
        ));
    }

    // JSON_ARRAY_GET already emits the wire representation, including
    // unquoted string elements. Parsing that text again loses strings.
    if name == "JSON_FORMAT"
        && let [arg @ Expr::Function { name: inner, .. }] = args.as_slice()
        && matches!(inner.as_str(), "JSON_ARRAY_GET" | "TRY_JSON_ARRAY_GET")
    {
        return Ok(Expr::Cast {
            expr: Box::new(arg.clone()),
            data_type: CastTarget::Utf8,
        });
    }
    // The columnar CHAR cast materializes padding. The checksum of a
    // fixed-width value excludes only those trailing space characters.
    if name == "__KAVEON_CHECKSUM_INPUT"
        && let [arg @ Expr::Function { name: cast, .. }] = args.as_slice()
        && cast.starts_with("KAVEON_CAST_TEXT_")
        && cast.ends_with("_CHAR")
    {
        return Ok(Expr::Function {
            name,
            args: vec![Expr::Function {
                name: "TRIM_TRAILING_CHARS".into(),
                args: vec![arg.clone(), Expr::Literal(ScalarValue::Utf8(" ".into()))],
            }],
        });
    }
    if matches!(name.as_str(), "LTRIM" | "RTRIM") {
        return lower_text_trim(&name, args);
    }

    if name == "TO_ISO8601" {
        if args.len() != 1 {
            return Err(sql_err("TO_ISO8601 expects one temporal input"));
        }
        if let Some(ast::Expr::TypedString { data_type, value }) = argument_expressions(func).next()
        {
            match data_type {
                ast::DataType::Date => name = "__KAVEON_FORMAT_ISO_DATE".into(),
                ast::DataType::Timestamp(_, _) => {
                    let precision = value
                        .split_once('.')
                        .map_or(0, |(_, s)| s.bytes().take_while(u8::is_ascii_digit).count());
                    if precision > 6 {
                        return Err(sql_err("timestamp literal precision exceeds six digits"));
                    }
                    name = format!("__KAVEON_FORMAT_ISO_{precision}");
                }
                _ => {}
            }
        }
        return Ok(Expr::Function { name, args });
    }
    if matches!(name.as_str(), "WITH_TIMEZONE" | "AT_TIMEZONE") {
        if args.len() != 2 {
            return Err(sql_err(
                "time zone conversion requires a timestamp and literal zone",
            ));
        }
        let zone = match &args[1] {
            Expr::Literal(ScalarValue::Utf8(zone))
                if is_supported_fixed_timezone(zone) || is_well_formed_iana_timezone_id(zone) =>
            {
                zone.trim().to_owned()
            }
            Expr::Literal(ScalarValue::Utf8(zone)) => {
                return Err(sql_err(format!("invalid time zone identifier '{zone}'")));
            }
            _ => return Err(sql_err("time zone conversion requires a literal zone")),
        };
        return Ok(Expr::Function {
            name: if name == "AT_TIMEZONE" {
                format!("AT_TIME_ZONE_{zone}")
            } else {
                format!("WITH_TIMEZONE_{zone}")
            },
            args: vec![args.remove(0)],
        });
    }

    // IS_JSON_SCALAR has only a JSON overload in Trino.  Literal arguments
    // have already been typed by this lowering pass, so reject a known wrong
    // overload during analysis with the protocol-stable FUNCTION_NOT_FOUND
    // identity instead of allowing the row evaluator to report a VARCHAR
    // execution mismatch.  Column argument types are resolved later from the
    // relation schema and remain on the normal planner path.
    if name == "IS_JSON_SCALAR"
        && matches!(
            args.first(),
            Some(Expr::Literal(
                ScalarValue::Int64(_)
                    | ScalarValue::Float64(_)
                    | ScalarValue::Bool(_)
                    | ScalarValue::Decimal128 { .. }
                    | ScalarValue::Decimal256 { .. }
            )) | Some(Expr::Cast {
                data_type: CastTarget::Int8
                    | CastTarget::Int16
                    | CastTarget::Int32
                    | CastTarget::Int64
                    | CastTarget::UInt8
                    | CastTarget::UInt16
                    | CastTarget::UInt32
                    | CastTarget::UInt64
                    | CastTarget::Float32
                    | CastTarget::Float64
                    | CastTarget::Decimal128 { .. },
                ..
            })
        )
    {
        let actual_type = match args.first() {
            Some(Expr::Literal(ScalarValue::Int64(_))) => "BIGINT",
            Some(Expr::Literal(ScalarValue::Float64(_))) => "DOUBLE",
            Some(Expr::Literal(ScalarValue::Bool(_))) => "BOOLEAN",
            Some(Expr::Literal(
                ScalarValue::Decimal128 { .. } | ScalarValue::Decimal256 { .. },
            )) => "DECIMAL",
            Some(Expr::Cast {
                data_type: CastTarget::Int8 | CastTarget::Int16 | CastTarget::Int32,
                ..
            }) => "INTEGER",
            Some(Expr::Cast {
                data_type: CastTarget::Int64 | CastTarget::UInt64,
                ..
            }) => "BIGINT",
            Some(Expr::Cast {
                data_type: CastTarget::UInt8 | CastTarget::UInt16 | CastTarget::UInt32,
                ..
            }) => "INTEGER",
            Some(Expr::Cast {
                data_type: CastTarget::Float32 | CastTarget::Float64,
                ..
            }) => "DOUBLE",
            Some(Expr::Cast {
                data_type: CastTarget::Decimal128 { .. },
                ..
            }) => "DECIMAL",
            _ => unreachable!("IS_JSON_SCALAR literal type was checked above"),
        };
        return Err(KaveonError::FunctionNotFound(format!(
            "IS_JSON_SCALAR({actual_type})"
        )));
    }

    if matches!(
        name.as_str(),
        "DATE_PART_SCALAR" | "DATE_TRUNC" | "DATE_ADD" | "DATE_SUB"
    ) && let Some(arg) = args.last_mut()
    {
        // The timestamp cast normalizes instants to UTC. Reattach the
        // literal's offset for local clock and calendar selectors.
        if let Expr::Cast {
            expr,
            data_type:
                CastTarget::TimestampMicros {
                    with_timezone: true,
                },
        } = &*arg
            && let Expr::Literal(ScalarValue::Utf8(text)) = expr.as_ref()
            && let Some(pos) = text.rfind(['+', '-']).filter(|pos| *pos > 10)
        {
            let zone = text[pos..].trim();
            if zone.len() == 6 && zone.is_ascii() && zone.as_bytes()[3] == b':' {
                *arg = Expr::Function {
                    name: format!("AT_TIME_ZONE_{zone}"),
                    args: vec![arg.clone()],
                };
            }
        }
    }
    // DATE_TRUNC weeks start on Monday. Keep the separate DATETRUNC
    // spelling on its existing Sunday-first default.
    if written_name == "DATE_TRUNC"
        && let Some(Expr::Literal(ScalarValue::Utf8(unit))) = args.first_mut()
        && unit.eq_ignore_ascii_case("week")
    {
        *unit = "ISO_WEEK".into();
    }
    if name == "DATE_PART_SCALAR" {
        if args.len() != 1 {
            return Err(sql_err(format!(
                "{written_name} requires exactly one date argument"
            )));
        }
        args.insert(0, Expr::Literal(ScalarValue::Utf8(written_name.clone())));
    }

    if is_json_object && json_object_absent_on_null {
        name = "JSON_OBJECT_ABSENT_ON_NULL".into();
    } else if is_json_array && json_object_absent_on_null {
        name = "JSON_ARRAY_ABSENT_ON_NULL".into();
    }

    // REPLICATE has SQL Server-specific negative-count and binary truncation
    // rules. The text path can preserve the negative-count contract for
    // row-local BIGINT counts; binary inputs remain outside the contract.
    let mut replicate_dynamic_count = None;
    if written_name == "REPLICATE" {
        if args.len() != 2 {
            return Err(sql_err("REPLICATE requires a text value and count"));
        }
        match args.get(1) {
            Some(Expr::Literal(ScalarValue::Int64(count))) if *count >= 0 => {}
            Some(Expr::Literal(ScalarValue::Int64(_))) => {
                return Err(sql_err(
                    "REPLICATE count must be a non-negative integer literal",
                ));
            }
            _ => {
                let count = args[1].clone();
                if !is_row_local_replicate_count(&count) {
                    return Err(sql_err(
                        "REPLICATE count must be a BIGINT expression or non-negative integer literal",
                    ));
                }
                replicate_dynamic_count = Some(count);
            }
        }
        name = "REPEAT".into();
    }

    // SQL Server's CHOOSE(index, value1, ...) is a bounded one-based
    // selection. Lower it to the existing vectorized CASE path so NULL and
    // out-of-range indexes naturally produce NULL without a bespoke runtime
    // operator.
    if name == "CHOOSE" {
        if args.len() < 2 {
            return Err(sql_err("CHOOSE requires an index and at least one value"));
        }
        let index = args.remove(0);
        let when_then = args
            .into_iter()
            .enumerate()
            .map(|(offset, value)| {
                (
                    Expr::BinaryOp {
                        left: Box::new(index.clone()),
                        op: BinaryOp::Eq,
                        right: Box::new(Expr::Literal(ScalarValue::Int64((offset + 1) as i64))),
                    },
                    value,
                )
            })
            .collect();
        return Ok(Expr::Case {
            operand: None,
            when_then,
            else_expr: Some(Box::new(Expr::Literal(ScalarValue::Null))),
        });
    }

    // SQL Server's IIF is the three-argument spelling of a searched CASE.
    // Lower it before planning so it inherits the existing vectorized CASE
    // null and type-resolution semantics in local and distributed execution.
    if name == "IIF" {
        let [condition, when_true, when_false] = args.as_slice() else {
            return Err(sql_err("IIF requires exactly three arguments"));
        };
        return Ok(Expr::Case {
            operand: None,
            when_then: vec![(condition.clone(), when_true.clone())],
            else_expr: Some(Box::new(when_false.clone())),
        });
    }

    // SQL Server's SQUARE is exactly POWER(value, 2). Lower it before
    // planning so it shares the existing vectorized numeric implementation
    // and distributed expression semantics.
    if name == "SQUARE" {
        if args.len() != 1 {
            return Err(sql_err("SQUARE requires exactly one argument"));
        }
        return Ok(Expr::Function {
            name: "POWER".into(),
            args: vec![args.remove(0), Expr::Literal(ScalarValue::Int64(2))],
        });
    }

    // Trino exposes calendar arithmetic as DATE_ADD/DATE_SUB(unit, amount,
    // value). Keep the unit validation in the SQL layer, then reuse the typed
    // vectorized date operators used by interval arithmetic.
    // Keep the unit validation in the SQL layer, then reuse the typed
    // vectorized date operators used by interval arithmetic.  The amount is
    // intentionally left as an expression so column-driven offsets retain
    // their per-row semantics.
    if name == "DATE_ADD" || name == "DATE_SUB" {
        let function_name = name.as_str();
        let subtract = name == "DATE_SUB";
        let [unit, amount, value] = args.as_slice() else {
            return Err(sql_err(format!(
                "{function_name} requires a unit, amount, and date or timestamp"
            )));
        };
        let unit = match unit {
            Expr::Literal(ScalarValue::Utf8(unit)) => unit.clone(),
            // T-SQL uses an unquoted datepart token (`DATEADD(dd, ...)`),
            // which sqlparser represents as an identifier expression.
            Expr::Column(unit) if !unit.contains('.') => unit.clone(),
            _ => {
                return Err(sql_err(format!(
                    "{function_name} unit must be a string literal or datepart identifier"
                )));
            }
        };
        let unit = match unit.trim().to_ascii_lowercase().as_str() {
            // SQL Server DATEADD treats these calendar aliases as day
            // offsets. Keep this normalization local to DATEADD; DATEPART
            // weekday numbering remains a separate deterministic contract.
            "weekday" | "dw" | "w" | "dayofyear" | "dy" | "y" => "day".into(),
            _ => normalize_tsql_date_unit(&unit),
        };
        let (operator, multiplier) = match unit.as_str() {
            "day" => ("DATE_ADD_DAYS", 1_i64),
            "week" => ("DATE_ADD_DAYS", 7),
            "month" => ("DATE_ADD_MONTHS", 1),
            "quarter" => ("DATE_ADD_MONTHS", 3),
            "year" => ("DATE_ADD_MONTHS", 12),
            "hour" => ("DATE_ADD_SECONDS", 3_600),
            "minute" => ("DATE_ADD_SECONDS", 60),
            "second" => ("DATE_ADD_SECONDS", 1),
            "millisecond" => ("DATE_ADD_MILLISECONDS", 1),
            "microsecond" => ("DATE_ADD_MICROSECONDS", 1),
            "nanosecond" => ("DATE_ADD_NANOSECONDS", 1),
            other => {
                return Err(sql_err(format!(
                    "{function_name} does not support unit '{other}'"
                )));
            }
        };
        let amount = if multiplier == 1 && !subtract {
            amount.clone()
        } else if let Expr::Literal(ScalarValue::Int64(value)) = amount {
            Expr::Literal(ScalarValue::Int64(
                value
                    .checked_mul(multiplier)
                    .and_then(|value| {
                        if subtract {
                            value.checked_neg()
                        } else {
                            Some(value)
                        }
                    })
                    .ok_or_else(|| sql_err(format!("{function_name} amount overflows INT64")))?,
            ))
        } else {
            Expr::BinaryOp {
                left: Box::new(amount.clone()),
                op: BinaryOp::Multiply,
                right: Box::new(Expr::Literal(ScalarValue::Int64(if subtract {
                    -multiplier
                } else {
                    multiplier
                }))),
            }
        };
        if let (
            Expr::Literal(ScalarValue::Int64(days)),
            Expr::Literal(ScalarValue::Int64(offset)),
        ) = (value, &amount)
        {
            let result = Expr::Literal(ScalarValue::Int64(match operator {
                "DATE_ADD_DAYS" => days.checked_add(*offset).ok_or_else(|| {
                    sql_err(format!("{function_name} day offset overflows INT64"))
                })?,
                "DATE_ADD_MONTHS" => add_months(*days, *offset),
                _ => {
                    return Err(sql_err(
                        "DATE_ADD hour/minute/second requires a timestamp operand",
                    ));
                }
            }));
            return Ok(Expr::Cast {
                expr: Box::new(result),
                data_type: CastTarget::Date32,
            });
        }
        return Ok(Expr::Function {
            name: operator.into(),
            args: vec![
                if matches!(value, Expr::Literal(ScalarValue::Int64(_))) {
                    Expr::Cast {
                        expr: Box::new(value.clone()),
                        data_type: CastTarget::Date32,
                    }
                } else {
                    value.clone()
                },
                amount,
            ],
        });
    }

    // Fabric/Azure SQL DATE_BUCKET uses the SQL Server default origin
    // (1900-01-01) when no origin is supplied. Width one is exactly the
    // existing DATE_TRUNC boundary. Wider literal widths use DATE_DIFF plus
    // a normalized remainder and the typed date-add operators. Custom origins
    // may be typed date/timestamp literals or bounded row-local date/timestamp
    // expressions. Widths may also be bounded row-local BIGINT expressions; invalid runtime
    // widths return a typed NULL instead of dividing by zero.
    if name == "DATE_BUCKET" {
        if !(args.len() == 3 || args.len() == 4) {
            return Err(sql_err(
                "DATE_BUCKET requires datepart, width, date, and optional origin",
            ));
        }
        let unit = match &args[0] {
            Expr::Literal(ScalarValue::Utf8(unit)) => unit.clone(),
            Expr::Column(unit) if !unit.contains('.') => unit.clone(),
            _ => {
                return Err(sql_err(
                    "DATE_BUCKET datepart must be a literal or identifier",
                ));
            }
        };
        let unit = normalize_tsql_date_unit(&unit);
        if !matches!(
            unit.as_str(),
            "year"
                | "quarter"
                | "month"
                | "week"
                | "day"
                | "hour"
                | "minute"
                | "second"
                | "millisecond"
                | "microsecond"
        ) {
            return Err(sql_err(format!(
                "DATE_BUCKET does not support datepart '{unit}' in the bounded Engine contract"
            )));
        }
        let (width, dynamic_width) = match &args[1] {
            Expr::Literal(ScalarValue::Int64(width)) if *width > 0 => (*width, None),
            Expr::Literal(ScalarValue::Int64(width)) => {
                return Err(sql_err(format!(
                    "DATE_BUCKET width {width} must be a positive literal"
                )));
            }
            expression if is_row_local_replicate_count(expression) => (1, Some(expression.clone())),
            _ => {
                return Err(sql_err(
                    "DATE_BUCKET width must be a positive BIGINT expression",
                ));
            }
        };
        let bucket_value = match &args[2] {
            // Typed DATE literals are represented as epoch-day integers by
            // the general expression lowering; restore the temporal type at
            // this date-only operator boundary.
            Expr::Literal(ScalarValue::Int64(_)) => Expr::Cast {
                expr: Box::new(args[2].clone()),
                data_type: CastTarget::Date32,
            },
            other => other.clone(),
        };
        let bucket_unit = if unit == "week" { "day" } else { unit.as_str() };
        let truncated = Expr::Function {
            name: "DATE_TRUNC".into(),
            args: vec![
                Expr::Literal(ScalarValue::Utf8(bucket_unit.to_owned())),
                bucket_value.clone(),
            ],
        };
        if dynamic_width.is_none() && width == 1 && args.len() == 3 {
            return Ok(truncated);
        }
        let origin_type = if matches!(
            unit.as_str(),
            "hour" | "minute" | "second" | "millisecond" | "microsecond"
        ) {
            CastTarget::TimestampMicros {
                with_timezone: false,
            }
        } else {
            CastTarget::Date32
        };
        let origin = if let Some(custom_origin) = args.get(3) {
            match custom_origin {
                Expr::Literal(ScalarValue::Int64(_))
                    if matches!(origin_type, CastTarget::Date32) =>
                {
                    Expr::Cast {
                        expr: Box::new(custom_origin.clone()),
                        data_type: CastTarget::Date32,
                    }
                }
                Expr::Cast {
                    data_type: CastTarget::TimestampMicros { .. },
                    ..
                } if matches!(origin_type, CastTarget::Date32) => Expr::Cast {
                    expr: Box::new(custom_origin.clone()),
                    data_type: CastTarget::Date32,
                },
                Expr::Cast {
                    data_type: CastTarget::TimestampMicros { .. },
                    ..
                } => custom_origin.clone(),
                expression if is_row_local_replicate_count(expression) => Expr::Cast {
                    expr: Box::new(expression.clone()),
                    data_type: origin_type.clone(),
                },
                _ => {
                    return Err(sql_err(
                        "DATE_BUCKET origin must be a typed DATE or TIMESTAMP expression",
                    ));
                }
            }
        } else {
            Expr::Cast {
                expr: Box::new(Expr::Literal(ScalarValue::Utf8("1900-01-01".into()))),
                data_type: origin_type.clone(),
            }
        };
        // DATE_BUCKET works in the unit's smallest calendar boundary.  The
        // width must be converted to that same unit before taking the
        // remainder: two weeks is fourteen days, two years is twenty-four
        // months, and hours/minutes need the seconds-based add operator.
        let (difference_unit, width_multiplier, add_operator, add_multiplier) = match unit.as_str()
        {
            "year" => ("month", 12_i64, "DATE_ADD_MONTHS", 1_i64),
            "quarter" => ("month", 3, "DATE_ADD_MONTHS", 1),
            "month" => ("month", 1, "DATE_ADD_MONTHS", 1),
            "week" => ("day", 7, "DATE_ADD_DAYS", 1),
            "day" => ("day", 1, "DATE_ADD_DAYS", 1),
            "hour" => ("hour", 1, "DATE_ADD_SECONDS", 3_600),
            "minute" => ("minute", 1, "DATE_ADD_SECONDS", 60),
            "second" => ("second", 1, "DATE_ADD_SECONDS", 1),
            "millisecond" => ("millisecond", 1, "DATE_ADD_MILLISECONDS", 1),
            "microsecond" => ("microsecond", 1, "DATE_ADD_MICROSECONDS", 1),
            _ => unreachable!("DATE_BUCKET unit was validated above"),
        };
        let custom_origin = args.len() == 4;
        let difference_input = if custom_origin {
            bucket_value.clone()
        } else {
            truncated.clone()
        };
        let difference = Expr::Function {
            name: "DATE_DIFF".into(),
            args: vec![
                Expr::Literal(ScalarValue::Utf8(difference_unit.to_owned())),
                origin.clone(),
                difference_input,
            ],
        };
        let width_expr = dynamic_width
            .clone()
            .unwrap_or(Expr::Literal(ScalarValue::Int64(width)));
        let invalid_width = Expr::Or(
            Box::new(Expr::IsNull(Box::new(width_expr.clone()))),
            Box::new(Expr::BinaryOp {
                left: Box::new(width_expr.clone()),
                op: BinaryOp::Le,
                right: Box::new(Expr::Literal(ScalarValue::Int64(0))),
            }),
        );
        // IF is eager in the vector evaluator, so use a safe divisor for the
        // arithmetic and mask invalid widths to NULL at the result boundary.
        let safe_width = if dynamic_width.is_some() {
            Expr::Function {
                name: "IF".into(),
                args: vec![
                    invalid_width.clone(),
                    Expr::Literal(ScalarValue::Int64(1)),
                    width_expr.clone(),
                ],
            }
        } else {
            width_expr.clone()
        };
        let safe_width_in_difference_units = if width_multiplier == 1 {
            safe_width.clone()
        } else if dynamic_width.is_some() {
            Expr::BinaryOp {
                left: Box::new(safe_width.clone()),
                op: BinaryOp::Multiply,
                right: Box::new(Expr::Literal(ScalarValue::Int64(width_multiplier))),
            }
        } else {
            Expr::Literal(ScalarValue::Int64(
                width
                    .checked_mul(width_multiplier)
                    .ok_or_else(|| sql_err("DATE_BUCKET width overflows its datepart"))?,
            ))
        };
        let remainder = Expr::Function {
            name: "MOD".into(),
            args: vec![difference.clone(), safe_width_in_difference_units.clone()],
        };
        let normalized_remainder = Expr::Function {
            name: "IF".into(),
            args: vec![
                Expr::BinaryOp {
                    left: Box::new(remainder.clone()),
                    op: BinaryOp::Lt,
                    right: Box::new(Expr::Literal(ScalarValue::Int64(0))),
                },
                Expr::BinaryOp {
                    left: Box::new(remainder.clone()),
                    op: BinaryOp::Plus,
                    right: Box::new(safe_width_in_difference_units),
                },
                remainder,
            ],
        };
        let signed_offset = if custom_origin {
            Expr::BinaryOp {
                left: Box::new(difference),
                op: BinaryOp::Minus,
                right: Box::new(normalized_remainder),
            }
        } else {
            Expr::BinaryOp {
                left: Box::new(normalized_remainder),
                op: BinaryOp::Multiply,
                right: Box::new(Expr::Literal(ScalarValue::Int64(-1))),
            }
        };
        let amount = if add_multiplier == 1 {
            signed_offset
        } else {
            Expr::BinaryOp {
                left: Box::new(signed_offset),
                op: BinaryOp::Multiply,
                right: Box::new(Expr::Literal(ScalarValue::Int64(add_multiplier))),
            }
        };
        let bucket_base = if custom_origin { origin } else { truncated };
        let bucket = Expr::Function {
            name: add_operator.into(),
            args: vec![bucket_base, amount],
        };
        if let Some(_width_expr) = dynamic_width {
            return Ok(Expr::Function {
                name: "IF".into(),
                args: vec![
                    invalid_width,
                    Expr::Cast {
                        expr: Box::new(Expr::Literal(ScalarValue::Null)),
                        data_type: origin_type,
                    },
                    bucket,
                ],
            });
        }
        return Ok(bucket);
    }

    // SQL Server's EOMONTH returns the last day of the month containing the
    // input, optionally shifted by a row-local number of months.  Lower it to
    // the existing typed date operators so it retains the same null,
    // calendar-month and distributed execution semantics as DATEADD.  Cast
    // first because SQL Server returns a DATE even when the input is a
    // timestamp.
    if name == "EOMONTH" {
        if !(args.len() == 1 || args.len() == 2) {
            return Err(sql_err("EOMONTH requires a date and optional month offset"));
        }
        let value = Expr::Cast {
            expr: Box::new(args[0].clone()),
            data_type: CastTarget::Date32,
        };
        let month_offset = args
            .get(1)
            .cloned()
            .unwrap_or(Expr::Literal(ScalarValue::Int64(0)));
        let shifted_offset = Expr::BinaryOp {
            left: Box::new(month_offset),
            op: BinaryOp::Plus,
            right: Box::new(Expr::Literal(ScalarValue::Int64(1))),
        };
        let month_start = Expr::Function {
            name: "DATE_TRUNC".into(),
            args: vec![Expr::Literal(ScalarValue::Utf8("month".into())), value],
        };
        let next_month = Expr::Function {
            name: "DATE_ADD_MONTHS".into(),
            args: vec![month_start, shifted_offset],
        };
        return Ok(Expr::Function {
            name: "DATE_ADD_DAYS".into(),
            args: vec![next_month, Expr::Literal(ScalarValue::Int64(-1))],
        });
    }

    // SQL Server's DATETIMEFROMPARTS constructs a timestamp from calendar
    // parts. Lower it through the existing typed DATE and timestamp arithmetic
    // operators so null propagation, calendar validation, and distributed
    // execution remain shared with the rest of the date surface.
    if name == "DATETIME_FROM_PARTS" {
        if args.len() != 7 {
            return Err(sql_err(
                "DATETIMEFROMPARTS requires year, month, day, hour, minute, second, and milliseconds",
            ));
        }
        let date = Expr::Function {
            name: "DATE_FROM_PARTS".into(),
            args: args[..3].to_vec(),
        };
        let timestamp = Expr::Cast {
            expr: Box::new(date),
            data_type: CastTarget::TimestampMicros {
                with_timezone: false,
            },
        };
        let seconds = Expr::BinaryOp {
            left: Box::new(Expr::BinaryOp {
                left: Box::new(args[3].clone()),
                op: BinaryOp::Multiply,
                right: Box::new(Expr::Literal(ScalarValue::Int64(3_600))),
            }),
            op: BinaryOp::Plus,
            right: Box::new(Expr::BinaryOp {
                left: Box::new(args[4].clone()),
                op: BinaryOp::Multiply,
                right: Box::new(Expr::Literal(ScalarValue::Int64(60))),
            }),
        };
        let seconds = Expr::BinaryOp {
            left: Box::new(seconds),
            op: BinaryOp::Plus,
            right: Box::new(args[5].clone()),
        };
        let shifted = Expr::Function {
            name: "DATE_ADD_SECONDS".into(),
            args: vec![timestamp, seconds],
        };
        return Ok(Expr::Function {
            name: "DATE_ADD_MILLISECONDS".into(),
            args: vec![shifted, args[6].clone()],
        });
    }

    // DATETIME2FROMPARTS is qualified for precisions representable by the
    // Engine's microsecond timestamp path without rounding. Precision 0..=3
    // maps the fraction argument to milliseconds; precision 4..=6 maps it to
    // microseconds. Precision 7 is rejected because 100-nanosecond storage is
    // not representable by the Engine's timestamp type.
    if name == "DATETIME2_FROM_PARTS" {
        if args.len() != 8 {
            return Err(sql_err(
                "DATETIME2FROMPARTS requires year, month, day, hour, minute, second, fractions, and precision",
            ));
        }
        let precision = match &args[7] {
            Expr::Literal(ScalarValue::Int64(value)) if (0..=6).contains(value) => *value,
            Expr::Literal(ScalarValue::Int64(_)) => {
                return Err(sql_err(
                    "DATETIME2FROMPARTS precision must be between 0 and 6",
                ));
            }
            _ => {
                return Err(sql_err(
                    "DATETIME2FROMPARTS precision must be a literal between 0 and 6",
                ));
            }
        };
        let date = Expr::Function {
            name: "DATE_FROM_PARTS".into(),
            args: args[..3].to_vec(),
        };
        let timestamp = Expr::Cast {
            expr: Box::new(date),
            data_type: CastTarget::TimestampMicros {
                with_timezone: false,
            },
        };
        let seconds = Expr::BinaryOp {
            left: Box::new(Expr::BinaryOp {
                left: Box::new(args[3].clone()),
                op: BinaryOp::Multiply,
                right: Box::new(Expr::Literal(ScalarValue::Int64(3_600))),
            }),
            op: BinaryOp::Plus,
            right: Box::new(Expr::BinaryOp {
                left: Box::new(args[4].clone()),
                op: BinaryOp::Multiply,
                right: Box::new(Expr::Literal(ScalarValue::Int64(60))),
            }),
        };
        let seconds = Expr::BinaryOp {
            left: Box::new(seconds),
            op: BinaryOp::Plus,
            right: Box::new(args[5].clone()),
        };
        let shifted = Expr::Function {
            name: "DATE_ADD_SECONDS".into(),
            args: vec![timestamp, seconds],
        };
        let fraction_scale = if precision <= 3 {
            10_i64.pow((3 - precision) as u32)
        } else {
            10_i64.pow((6 - precision) as u32)
        };
        let fraction = if fraction_scale == 1 {
            args[6].clone()
        } else {
            Expr::BinaryOp {
                left: Box::new(args[6].clone()),
                op: BinaryOp::Multiply,
                right: Box::new(Expr::Literal(ScalarValue::Int64(fraction_scale))),
            }
        };
        return Ok(Expr::Function {
            name: if precision <= 3 {
                "DATE_ADD_MILLISECONDS".into()
            } else {
                "DATE_ADD_MICROSECONDS".into()
            },
            args: vec![shifted, fraction],
        });
    }

    // DATETIMEOFFSETFROMPARTS is qualified as a normalized UTC instant. The
    // offset components are required to be literals so the planner can
    // validate SQL Server's bounded +/-14-hour contract before execution.
    // Precision 7 would require 100-nanosecond storage, which is not
    // representable by the Engine's microsecond timestamp path.
    if name == "DATETIMEOFFSET_FROM_PARTS" {
        if args.len() != 10 {
            return Err(sql_err(
                "DATETIMEOFFSETFROMPARTS requires year, month, day, hour, minute, second, fractions, precision, timezone hour, and timezone minute",
            ));
        }
        let literal_i64 = |arg: &Expr, label: &str| match arg {
            Expr::Literal(ScalarValue::Int64(value)) => Ok(*value),
            _ => Err(sql_err(format!(
                "DATETIMEOFFSETFROMPARTS {label} must be an integer literal"
            ))),
        };
        let precision = literal_i64(&args[7], "precision")?;
        if !(0..=6).contains(&precision) {
            return Err(sql_err(
                "DATETIMEOFFSETFROMPARTS precision must be between 0 and 6",
            ));
        }
        let offset_hour = literal_i64(&args[8], "timezone hour")?;
        let offset_minute = literal_i64(&args[9], "timezone minute")?;
        if !(-14..=14).contains(&offset_hour) || !(0..=59).contains(&offset_minute) {
            return Err(sql_err(
                "DATETIMEOFFSETFROMPARTS timezone offset is outside the supported range",
            ));
        }
        if offset_hour == 14 && offset_minute != 0 {
            return Err(sql_err(
                "DATETIMEOFFSETFROMPARTS timezone offset exceeds 14 hours",
            ));
        }
        if offset_hour < 0 && offset_minute != 0 {
            return Err(sql_err(
                "DATETIMEOFFSETFROMPARTS timezone hour and minute must have a consistent sign",
            ));
        }
        let offset_seconds = offset_hour
            .checked_mul(3_600)
            .and_then(|value| value.checked_add(offset_minute.checked_mul(60)?))
            .ok_or_else(|| sql_err("DATETIMEOFFSETFROMPARTS timezone offset overflows"))?;
        let date = Expr::Function {
            name: "DATE_FROM_PARTS".into(),
            args: args[..3].to_vec(),
        };
        let timestamp = Expr::Cast {
            expr: Box::new(date),
            data_type: CastTarget::TimestampMicros {
                with_timezone: false,
            },
        };
        let seconds = Expr::BinaryOp {
            left: Box::new(Expr::BinaryOp {
                left: Box::new(args[3].clone()),
                op: BinaryOp::Multiply,
                right: Box::new(Expr::Literal(ScalarValue::Int64(3_600))),
            }),
            op: BinaryOp::Plus,
            right: Box::new(Expr::BinaryOp {
                left: Box::new(args[4].clone()),
                op: BinaryOp::Multiply,
                right: Box::new(Expr::Literal(ScalarValue::Int64(60))),
            }),
        };
        let seconds = Expr::BinaryOp {
            left: Box::new(Expr::BinaryOp {
                left: Box::new(seconds),
                op: BinaryOp::Plus,
                right: Box::new(args[5].clone()),
            }),
            op: BinaryOp::Minus,
            right: Box::new(Expr::Literal(ScalarValue::Int64(offset_seconds))),
        };
        let shifted = Expr::Function {
            name: "DATE_ADD_SECONDS".into(),
            args: vec![timestamp, seconds],
        };
        let shifted = Expr::Function {
            name: "NORMALIZE_UTC_TIMESTAMP".into(),
            args: vec![shifted],
        };
        let fraction_scale = 10_i64.pow((6 - precision) as u32);
        let fraction = if fraction_scale == 1 {
            args[6].clone()
        } else {
            Expr::BinaryOp {
                left: Box::new(args[6].clone()),
                op: BinaryOp::Multiply,
                right: Box::new(Expr::Literal(ScalarValue::Int64(fraction_scale))),
            }
        };
        return Ok(Expr::Function {
            name: "DATE_ADD_MICROSECONDS".into(),
            args: vec![shifted, fraction],
        });
    }

    // TIMEFROMPARTS is evaluated by the vectorized TIME constructor. Keep the
    // five-argument form (hour, minute, seconds, fractions, precision) and
    // validate precision in the executor so row-wise NULLs remain possible.
    if name == "TIME_FROM_PARTS" {
        if args.len() != 5 {
            return Err(sql_err(
                "TIMEFROMPARTS requires hour, minute, seconds, fractions, and precision",
            ));
        }
        return Ok(Expr::Function {
            name: "TIME_FROM_PARTS".into(),
            args,
        });
    }

    // SMALLDATETIMEFROMPARTS has minute precision: construct a timestamp
    // from the calendar date and add only the hour/minute offset, leaving
    // seconds at zero as SQL Server does.
    if name == "SMALLDATETIME_FROM_PARTS" {
        if args.len() != 5 {
            return Err(sql_err(
                "SMALLDATETIMEFROMPARTS requires year, month, day, hour, and minute",
            ));
        }
        let date = Expr::Function {
            name: "DATE_FROM_PARTS".into(),
            args: args[..3].to_vec(),
        };
        let timestamp = Expr::Cast {
            expr: Box::new(date),
            data_type: CastTarget::TimestampMicros {
                with_timezone: false,
            },
        };
        let seconds = Expr::BinaryOp {
            left: Box::new(Expr::BinaryOp {
                left: Box::new(args[3].clone()),
                op: BinaryOp::Multiply,
                right: Box::new(Expr::Literal(ScalarValue::Int64(3_600))),
            }),
            op: BinaryOp::Plus,
            right: Box::new(Expr::BinaryOp {
                left: Box::new(args[4].clone()),
                op: BinaryOp::Multiply,
                right: Box::new(Expr::Literal(ScalarValue::Int64(60))),
            }),
        };
        return Ok(Expr::Function {
            name: "DATE_ADD_SECONDS".into(),
            args: vec![timestamp, seconds],
        });
    }

    // DATEPART's unquoted datepart token is parsed as an identifier. Preserve
    // that normalization for DATEFIRST-specialized internal names as well as
    // the default spelling, so rewriting the session prefix never turns `dw`
    // into a source-column lookup.
    if name == "DATE_PART_TSQL" || name.starts_with("DATE_PART_TSQL_") {
        if args.len() != 2 {
            return Err(sql_err(
                "DATEPART requires a datepart and date or timestamp",
            ));
        }
        let unit = match &args[0] {
            Expr::Literal(ScalarValue::Utf8(unit)) => unit.clone(),
            Expr::Column(unit) if !unit.contains('.') => unit.clone(),
            _ => return Err(sql_err("DATEPART datepart must be a literal or identifier")),
        };
        return Ok(Expr::Function {
            name,
            args: vec![
                Expr::Literal(ScalarValue::Utf8(normalize_tsql_date_unit(&unit))),
                args[1].clone(),
            ],
        });
    }

    // DATENAME uses the same datepart vocabulary as DATEPART but returns the
    // locale-independent English name/number as text. Normalize SQL Server's
    // unquoted datepart identifier before it reaches the vectorized executor.
    if name == "DATE_NAME" {
        if args.len() != 2 {
            return Err(sql_err(
                "DATENAME requires a datepart and date or timestamp",
            ));
        }
        let unit = match &args[0] {
            Expr::Literal(ScalarValue::Utf8(unit)) => unit.clone(),
            Expr::Column(unit) if !unit.contains('.') => unit.clone(),
            _ => return Err(sql_err("DATENAME datepart must be a literal or identifier")),
        };
        return Ok(Expr::Function {
            name: "DATE_NAME".into(),
            args: vec![
                Expr::Literal(ScalarValue::Utf8(normalize_tsql_date_unit(&unit))),
                args[1].clone(),
            ],
        });
    }

    // Trino's TRY(expr) turns failures in a scalar expression into NULL.  A
    // safe cast is the most common and most useful form in lake queries, and
    // JSON_PARSE has the same row-local failure contract.  Lower both forms
    // to the vectorized safe evaluators already used by TRY_CAST and
    // TRY_JSON_PARSE.  Other expressions are rejected explicitly until the
    // executor can mask arbitrary per-row failures without changing their
    // normal error semantics.
    if name == "TRY" {
        let [argument] = args.as_slice() else {
            return Err(sql_err("TRY requires exactly one argument"));
        };
        return match argument.clone() {
            Expr::BinaryOp {
                op:
                    BinaryOp::Plus
                    | BinaryOp::Minus
                    | BinaryOp::Multiply
                    | BinaryOp::TrinoMultiply
                    | BinaryOp::Divide
                    | BinaryOp::Modulo,
                ..
            } => Ok(Expr::Function {
                name: "TRY_ARITHMETIC".into(),
                args: vec![argument.clone()],
            }),
            Expr::Cast { expr, data_type } => Ok(Expr::Function {
                name: format!("TRY_CAST_{}", cast_target_name(data_type)),
                args: vec![*expr],
            }),
            Expr::Function {
                name: inner_name,
                args: inner_args,
            } if inner_args.len() == 1
                && ["JSON_PARSE", "JSON_FORMAT"]
                    .iter()
                    .any(|supported| inner_name.eq_ignore_ascii_case(supported)) =>
            {
                Ok(Expr::Function {
                    name: format!("TRY_{inner_name}"),
                    args: inner_args,
                })
            }
            Expr::Function {
                name: inner_name,
                args: inner_args,
            } if inner_args.len() == 2 && inner_name.eq_ignore_ascii_case("JSON_ARRAY_GET") => {
                Ok(Expr::Function {
                    name: "TRY_JSON_ARRAY_GET".into(),
                    args: inner_args,
                })
            }
            _ => Err(sql_err(
                "TRY currently supports arithmetic, CAST, JSON_PARSE, JSON_FORMAT, and JSON_ARRAY_GET expressions",
            )),
        };
    }

    let array_agg_filter = if name == "ARRAY_AGG" {
        if func.over.is_some() && func.filter.is_some() {
            return Err(sql_err("ARRAY_AGG FILTER with OVER is unsupported"));
        }
        func.filter
            .as_ref()
            .map(|filter| ast_expr_to_expr(filter))
            .transpose()?
            .map(|filter| {
                if supported_array_agg_filter(&filter) {
                    Ok(filter)
                } else {
                    Err(sql_err(
                        "ARRAY_AGG FILTER supports only column predicates, comparisons, AND/OR/NOT, IS NULL, BETWEEN, and IN",
                    ))
                }
            })
            .transpose()?
    } else {
        None
    };

    if matches!(
        name.as_str(),
        "CORR"
            | "COVAR_POP"
            | "COVAR_SAMP"
            | "MAP_AGG"
            | "MULTIMAP_AGG"
            | "__KAVEON_HISTOGRAM_INPUT"
            | "MIN_BY"
            | "MAX_BY"
            | "REGR_SLOPE"
            | "REGR_INTERCEPT"
    ) {
        args = vec![paired_argument(func, &name)?];
    }

    if matches!(name.as_str(), "ANY_VALUE" | "ARBITRARY") {
        args = vec![arbitrary_argument(func)?];
        name = "MAX_BY".to_owned();
    }

    // Trino's COUNT_IF(predicate) is COUNT(*) FILTER (WHERE predicate).
    // Lower it to the existing null-preserving COUNT path so local,
    // distributed, spill, and window execution retain one implementation.
    if name == "COUNT_IF" {
        let [predicate] = args.as_slice() else {
            return Err(sql_err("COUNT_IF requires exactly one boolean argument"));
        };
        if matches!(predicate, Expr::Star) {
            return Err(sql_err("COUNT_IF requires a boolean argument"));
        }
        let condition = if let Some(filter) = &func.filter {
            Expr::And(
                Box::new(predicate.clone()),
                Box::new(ast_expr_to_expr(filter)?),
            )
        } else {
            predicate.clone()
        };
        args = vec![Expr::Case {
            operand: None,
            when_then: vec![(condition, Expr::Literal(ScalarValue::Int64(1)))],
            else_expr: Some(Box::new(Expr::Literal(ScalarValue::Null))),
        }];
        name = "COUNT".to_owned();
    }

    if let Some(filter) = &func.filter
        && !is_count_if
        && !matches!(
            name.as_str(),
            "CORR"
                | "COVAR_POP"
                | "COVAR_SAMP"
                | "MAP_AGG"
                | "MULTIMAP_AGG"
                | "__KAVEON_HISTOGRAM_INPUT"
                | "MIN_BY"
                | "MAX_BY"
                | "REGR_SLOPE"
                | "REGR_INTERCEPT"
        )
    {
        if !is_aggregate_function(&name) {
            return Err(sql_err(format!(
                "FILTER is only supported on aggregate functions, not {name}"
            )));
        }
        if name == "APPROX_MOST_FREQUENT" {
            let Some(value) = args.get(1).cloned() else {
                return Err(sql_err(
                    "APPROX_MOST_FREQUENT requires buckets, a value, and capacity",
                ));
            };
            args[1] = aggregate_filter_expr(&name, value, filter)?;
            return Ok(Expr::Function { name, args });
        }
        let argument = args.first().cloned().unwrap_or(Expr::Star);
        // FILTER qualifies the value argument only.  Preserve ordered-set
        // parameters such as APPROX_PERCENTILE's percentile (or percentile
        // array) so the projection still names the same aggregate output as
        // the aggregate collector below.
        let filtered = if name == "ARRAY_AGG" {
            argument
        } else {
            aggregate_filter_expr(&name, argument, filter)?
        };
        if args.is_empty() {
            args = vec![filtered];
        } else {
            args[0] = filtered;
        }
    }

    // SQL Server/Fabric PERCENTILE_CONT is an ordered-set window function.
    // Keep the first release deliberately bounded: one literal fraction and
    // one order key. The executor evaluates the partition-wide continuous
    // interpolation over that key and rejects ambiguous dynamic forms.
    let percentile_order = if matches!(name.as_str(), "PERCENTILE_CONT" | "PERCENTILE_DISC") {
        if func.over.is_none() {
            return Err(sql_err("ordered percentile requires an OVER clause"));
        }
        if args.len() != 1 {
            return Err(sql_err(
                "ordered percentile requires exactly one literal fraction",
            ));
        }
        let fraction = match &args[0] {
            Expr::Literal(ScalarValue::Int64(value)) => *value as f64,
            Expr::Literal(ScalarValue::Float64(value)) => *value,
            Expr::Literal(ScalarValue::Decimal128 { value, scale, .. }) => {
                *value as f64 / 10f64.powi(i32::from(*scale))
            }
            _ => {
                return Err(sql_err(
                    "ordered percentile fraction must be a numeric literal",
                ));
            }
        };
        if !fraction.is_finite() || !(0.0..=1.0).contains(&fraction) {
            return Err(sql_err(
                "ordered percentile fraction must be between 0 and 1",
            ));
        }
        let order = func
            .within_group
            .first()
            .ok_or_else(|| sql_err("ordered percentile requires one WITHIN GROUP order key"))?;
        if func.within_group.len() != 1 || order.nulls_first.is_some() {
            return Err(sql_err(
                "ordered percentile supports exactly one order key without explicit NULLS placement",
            ));
        }
        let value = ast_expr_to_expr(&order.expr)?;
        args = vec![value.clone(), Expr::Literal(ScalarValue::Float64(fraction))];
        Some((value, order.asc.unwrap_or(true), false))
    } else {
        None
    };

    if let Some(over) = &func.over {
        // Aggregate FILTER has already been lowered above to a
        // null-preserving CASE argument, so window execution can reuse the
        // same implementation as grouped aggregates.  Ordered-set clauses
        // still require separate semantics.  Value windows carry IGNORE NULLS
        // in the internal name so the executor can apply it to the frame.
        if !func.within_group.is_empty() && percentile_order.is_none() {
            return Err(sql_err("window WITHIN GROUP is unsupported"));
        }
        let window_name = match func.null_treatment {
            None | Some(ast::NullTreatment::RespectNulls) => name.clone(),
            Some(ast::NullTreatment::IgnoreNulls)
                if matches!(
                    name.as_str(),
                    "FIRST_VALUE" | "LAST_VALUE" | "NTH_VALUE" | "LAG" | "LEAD"
                ) =>
            {
                format!("{name}_IGNORE_NULLS")
            }
            Some(ast::NullTreatment::IgnoreNulls) => {
                return Err(sql_err(format!(
                    "IGNORE NULLS is unsupported for window function {name}"
                )));
            }
        };
        let window_distinct = matches!(
            &func.args,
            ast::FunctionArguments::List(list)
                if matches!(list.duplicate_treatment, Some(ast::DuplicateTreatment::Distinct))
        );
        if let ast::FunctionArguments::List(list) = &func.args
            && !list.clauses.is_empty()
        {
            return Err(sql_err(
                "argument clauses in window functions are unsupported",
            ));
        }
        if window_distinct && !matches!(name.as_str(), "COUNT" | "SUM" | "AVG" | "MIN" | "MAX") {
            return Err(sql_err(format!(
                "DISTINCT is unsupported for window function {name}"
            )));
        }
        let (partition_by, mut order_by, frame) = match over {
            ast::WindowType::WindowSpec(spec) => {
                let partition_by = spec
                    .partition_by
                    .iter()
                    .map(ast_expr_to_expr)
                    .collect::<Result<Vec<_>>>()?;
                let order_by = spec
                    .order_by
                    .iter()
                    .map(|ob| {
                        let expr = ast_expr_to_expr(&ob.expr)?;
                        let asc = ob.asc.unwrap_or(true);
                        // Trino defaults window ordering to NULLS LAST; retain
                        // an explicit NULLS FIRST/LAST clause when supplied.
                        let nulls_first = ob.nulls_first.unwrap_or(false);
                        Ok((expr, asc, nulls_first))
                    })
                    .collect::<Result<Vec<_>>>()?;
                let frame = spec
                    .window_frame
                    .as_ref()
                    .map(ast_window_frame)
                    .transpose()?;
                (partition_by, order_by, frame)
            }
            ast::WindowType::NamedWindow(_) => {
                return Err(sql_err("named windows are not supported"));
            }
        };
        if let Some((expr, asc, nulls_first)) = percentile_order {
            if !order_by.is_empty() {
                return Err(sql_err(
                    "ordered percentile cannot combine WITHIN GROUP with window ORDER BY",
                ));
            }
            order_by.push((expr, asc, nulls_first));
        }
        return Ok(Expr::WindowFunction {
            name: if window_distinct {
                format!("{window_name}_DISTINCT")
            } else {
                window_name
            },
            args,
            partition_by,
            order_by,
            frame,
        });
    }

    let mut args = if args.len() == 1
        && func
            .name
            .to_string()
            .eq_ignore_ascii_case("APPROX_DISTINCT")
    {
        let mut args = args;
        args.push(Expr::Literal(ScalarValue::Float64(DEFAULT_DISTINCT_ERROR)));
        args
    } else if name == "APPROX_COUNT_DISTINCT" && args.len() == 2 {
        let mut args = args;
        if matches!(args[1], Expr::Literal(ScalarValue::Null)) {
            args = vec![Expr::Literal(ScalarValue::Null)];
        } else {
            args[1] = normalise_fraction(args[1].clone());
        }
        args
    } else if name == "APPROX_PERCENTILE" {
        approx_percentile_call(func, args.into_iter().next().unwrap_or(Expr::Star))?.arguments()
    } else {
        args
    };

    // SQL Server's GETDATE/SYSDATETIME (and the equivalent Trino current
    // timestamp functions) are stable for one statement. Materialize the
    // coordinator's statement instant in the logical plan so every local and
    // distributed fragment observes the same value instead of sampling its
    // own worker clock. The value is represented as an integer microsecond
    // timestamp and cast through the normal vectorized timestamp path.
    if matches!(name.as_str(), "CURRENT_TIMESTAMP" | "CURRENT_DATE" | "NOW") && args.is_empty() {
        let micros = planning_now_micros();
        if name == "CURRENT_DATE" {
            let days = micros / 86_400_000_000;
            return Ok(Expr::Cast {
                expr: Box::new(Expr::Literal(ScalarValue::Int64(days))),
                data_type: CastTarget::Date32,
            });
        }
        // SQL Server aliases lower to the same canonical name but return
        // unzoned timestamps. The SQL statement clock reports UTC milliseconds.
        let with_timezone = matches!(written_name.as_str(), "NOW" | "CURRENT_TIMESTAMP");
        let value = if with_timezone {
            micros.div_euclid(1000) * 1000
        } else {
            micros
        };
        return Ok(Expr::Cast {
            expr: Box::new(Expr::Literal(ScalarValue::Int64(value))),
            data_type: CastTarget::TimestampMicros { with_timezone },
        });
    }
    if let Some(count) = replicate_dynamic_count {
        let repeat = Expr::Function { name, args };
        return Ok(Expr::Case {
            operand: None,
            when_then: vec![(
                Expr::BinaryOp {
                    left: Box::new(count),
                    op: BinaryOp::Lt,
                    right: Box::new(Expr::Literal(ScalarValue::Int64(0))),
                },
                Expr::Cast {
                    expr: Box::new(Expr::Literal(ScalarValue::Null)),
                    data_type: CastTarget::Utf8,
                },
            )],
            else_expr: Some(Box::new(repeat)),
        });
    }
    if name == "CARDINALITY" && matches!(args.as_slice(),[arg] if is_sketch_result(arg)) {
        name = "KAVEON_HLL_CARDINALITY".into();
    }
    if matches!(name.as_str(), "CONTAINS" | "KAVEON_TYPED_CONTAINS")
        && let [_, addr] = args.as_slice()
        && is_ip_result(addr)
    {
        name = "KAVEON_NETWORK_CONTAINS".into();
    }
    // The pair expression carries the histogram schema. Match the shared
    // aggregate state name used by the projection and aggregate collector.
    if name == "__KAVEON_HISTOGRAM_INPUT" {
        name = "MULTIMAP_AGG".into();
    }
    // LISTAGG's separator is optional and defaults to the empty string.
    // Materialize that default in the normalized expression so the
    // aggregate-reference name matches the execution aggregate's arguments
    // in both the local and distributed planners.
    if written_name == "LISTAGG" && name == "STRING_AGG" && args.len() == 1 {
        args.push(Expr::Literal(ScalarValue::Utf8(String::new())));
    }
    // GROUPING(x, y, ...) is the Trino spelling of GROUPING_ID(x, y, ...).
    // The existing GROUPING_ID lowering computes the bit vector using the
    // grouping-set markers, so preserve the distinction for one argument and
    // normalize only the multi-key form.
    if name == "GROUPING" && args.len() > 1 {
        name = "GROUPING_ID".into();
    }
    if name == "ARRAY_AGG"
        && let Some(filter) = array_agg_filter
    {
        let value = args
            .first()
            .cloned()
            .ok_or_else(|| sql_err("ARRAY_AGG requires exactly one value expression"))?;
        let distinct = matches!(
            &func.args,
            ast::FunctionArguments::List(list)
                if list.duplicate_treatment == Some(ast::DuplicateTreatment::Distinct)
        );
        let order_by = match &func.args {
            ast::FunctionArguments::List(list) => {
                let clauses = list
                    .clauses
                    .iter()
                    .filter_map(|clause| match clause {
                        ast::FunctionArgumentClause::OrderBy(order_by) => Some(order_by),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                if clauses.len() > 1 {
                    return Err(sql_err("ARRAY_AGG accepts one ORDER BY clause"));
                }
                clauses
                    .first()
                    .map(|order_by| {
                        order_by
                            .iter()
                            .map(|order| {
                                Ok((
                                    ast_expr_to_expr(&order.expr)?,
                                    !matches!(order.asc, Some(false)),
                                    order
                                        .nulls_first
                                        .unwrap_or(matches!(order.asc, Some(false))),
                                ))
                            })
                            .collect::<Result<Vec<_>>>()
                    })
                    .transpose()?
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(key, ascending, nulls_first)| Expr::Function {
                        name: "__KAVEON_ARRAY_AGG_ORDER_KEY".into(),
                        args: vec![
                            key,
                            Expr::Literal(ScalarValue::Bool(ascending)),
                            Expr::Literal(ScalarValue::Bool(nulls_first)),
                        ],
                    })
                    .collect()
            }
            _ => Vec::new(),
        };
        return Ok(Expr::Function {
            name: "__KAVEON_FILTERED_ARRAY_AGG".into(),
            args: {
                let mut marker_args =
                    vec![value, filter, Expr::Literal(ScalarValue::Bool(distinct))];
                marker_args.extend(order_by);
                marker_args
            },
        });
    }

    let call = Expr::Function { name, args };
    if matches!(written_name.as_str(), "COUNT" | "SUM" | "AVG")
        && matches!(&func.args, ast::FunctionArguments::List(list)
            if list.duplicate_treatment == Some(ast::DuplicateTreatment::Distinct))
    {
        return Ok(distinct_call(call));
    }
    Ok(call)
}

/// Normalize SQL Server/Fabric datepart spellings to the canonical Trino
/// units used by the vectorized date operators.  The parser accepts the
/// spelling, but execution must not silently treat an abbreviated unit as an
/// unknown function argument.
fn normalize_tsql_date_unit(unit: &str) -> String {
    match unit.trim().to_ascii_lowercase().as_str() {
        "yy" | "yyyy" => "year".into(),
        "qq" | "q" => "quarter".into(),
        "mm" | "m" => "month".into(),
        "wk" | "ww" => "week".into(),
        "dd" | "d" => "day".into(),
        "hh" => "hour".into(),
        "mi" | "n" => "minute".into(),
        "ss" | "s" => "second".into(),
        "ms" => "millisecond".into(),
        "mcs" | "us" => "microsecond".into(),
        "ns" => "nanosecond".into(),
        other => other.into(),
    }
}

fn is_row_local_replicate_count(expr: &Expr) -> bool {
    match expr {
        Expr::Column(_) => true,
        Expr::Literal(ScalarValue::Int64(_)) => true,
        Expr::BinaryOp { left, right, .. } => {
            is_row_local_replicate_count(left) && is_row_local_replicate_count(right)
        }
        Expr::Cast { expr, .. } => is_row_local_replicate_count(expr),
        Expr::Function { name, args } => {
            !is_aggregate_function(name) && args.iter().all(is_row_local_replicate_count)
        }
        Expr::Case {
            operand,
            when_then,
            else_expr,
        } => {
            operand.as_deref().is_none_or(is_row_local_replicate_count)
                && when_then.iter().all(|(condition, value)| {
                    is_row_local_replicate_count(condition) && is_row_local_replicate_count(value)
                })
                && else_expr
                    .as_deref()
                    .is_none_or(is_row_local_replicate_count)
        }
        _ => false,
    }
}

/// Normalize the bounded literal DATE styles shared by SQL Server and
/// Fabric. Runtime expressions intentionally remain fail-closed until their
/// style semantics are vectorized as well.
fn normalize_tsql_date_literal(value: &str, style: u32) -> Option<String> {
    let value = value.trim();
    let (year, month, day) = match style {
        1 | 101 => {
            let mut parts = value.split('/');
            let month = parts.next()?.parse::<u32>().ok()?;
            let day = parts.next()?.parse::<u32>().ok()?;
            let year = parts.next()?.parse::<i32>().ok()?;
            (year, month, day)
        }
        103 => {
            let mut parts = value.split('/');
            let day = parts.next()?.parse::<u32>().ok()?;
            let month = parts.next()?.parse::<u32>().ok()?;
            let year = parts.next()?.parse::<i32>().ok()?;
            (year, month, day)
        }
        106 | 107 => {
            let normalized = value.replace(',', " ");
            let mut parts = normalized.split_whitespace();
            let first = parts.next()?.to_ascii_lowercase();
            let second = parts.next()?;
            let third = parts.next()?;
            let month = |name: &str| match name {
                "jan" | "january" => Some(1),
                "feb" | "february" => Some(2),
                "mar" | "march" => Some(3),
                "apr" | "april" => Some(4),
                "may" => Some(5),
                "jun" | "june" => Some(6),
                "jul" | "july" => Some(7),
                "aug" | "august" => Some(8),
                "sep" | "september" => Some(9),
                "oct" | "october" => Some(10),
                "nov" | "november" => Some(11),
                "dec" | "december" => Some(12),
                _ => None,
            };
            if style == 106 {
                (
                    third.parse::<i32>().ok()?,
                    month(&second.to_ascii_lowercase())?,
                    first.parse::<u32>().ok()?,
                )
            } else {
                (
                    third.parse::<i32>().ok()?,
                    month(&first)?,
                    second.parse::<u32>().ok()?,
                )
            }
        }
        102 => {
            if value.len() != 10
                || value.as_bytes().get(4) != Some(&b'.')
                || value.as_bytes().get(7) != Some(&b'.')
            {
                return None;
            }
            (
                value[0..4].parse::<i32>().ok()?,
                value[5..7].parse::<u32>().ok()?,
                value[8..10].parse::<u32>().ok()?,
            )
        }
        104 | 105 => {
            let separator = if style == 104 { b'.' } else { b'-' };
            if value.len() != 10
                || value.as_bytes().get(2) != Some(&separator)
                || value.as_bytes().get(5) != Some(&separator)
            {
                return None;
            }
            (
                value[6..10].parse::<i32>().ok()?,
                value[3..5].parse::<u32>().ok()?,
                value[0..2].parse::<u32>().ok()?,
            )
        }
        110 => {
            if value.len() != 10
                || value.as_bytes().get(2) != Some(&b'-')
                || value.as_bytes().get(5) != Some(&b'-')
            {
                return None;
            }
            (
                value[6..10].parse::<i32>().ok()?,
                value[0..2].parse::<u32>().ok()?,
                value[3..5].parse::<u32>().ok()?,
            )
        }
        111 => {
            if value.len() != 10
                || value.as_bytes().get(4) != Some(&b'/')
                || value.as_bytes().get(7) != Some(&b'/')
            {
                return None;
            }
            (
                value[0..4].parse::<i32>().ok()?,
                value[5..7].parse::<u32>().ok()?,
                value[8..10].parse::<u32>().ok()?,
            )
        }
        0 => {
            let normalized = value.replace(',', " ");
            let mut parts = normalized.split_whitespace();
            let month_name = parts.next()?.to_ascii_lowercase();
            let day = parts.next()?.parse::<u32>().ok()?;
            let year = parts.next()?.parse::<i32>().ok()?;
            let month = match month_name.as_str() {
                "jan" | "january" => 1,
                "feb" | "february" => 2,
                "mar" | "march" => 3,
                "apr" | "april" => 4,
                "may" => 5,
                "jun" | "june" => 6,
                "jul" | "july" => 7,
                "aug" | "august" => 8,
                "sep" | "september" => 9,
                "oct" | "october" => 10,
                "nov" | "november" => 11,
                "dec" | "december" => 12,
                _ => return None,
            };
            (year, month, day)
        }
        23 => {
            if value.len() != 10
                || value.as_bytes().get(4) != Some(&b'-')
                || value.as_bytes().get(7) != Some(&b'-')
            {
                return None;
            }
            (
                value[0..4].parse::<i32>().ok()?,
                value[5..7].parse::<u32>().ok()?,
                value[8..10].parse::<u32>().ok()?,
            )
        }
        20 | 120 | 21 | 121 => {
            if value.len() < 19 || value.as_bytes().get(10) != Some(&b' ') {
                return None;
            }
            if value.as_bytes().get(4) != Some(&b'-') || value.as_bytes().get(7) != Some(&b'-') {
                return None;
            }
            (
                value[0..4].parse::<i32>().ok()?,
                value[5..7].parse::<u32>().ok()?,
                value[8..10].parse::<u32>().ok()?,
            )
        }
        126 => {
            if value.len() < 19
                || !matches!(value.as_bytes().get(10), Some(b'T') | Some(b' '))
                || value.as_bytes().get(4) != Some(&b'-')
                || value.as_bytes().get(7) != Some(&b'-')
            {
                return None;
            }
            (
                value[0..4].parse::<i32>().ok()?,
                value[5..7].parse::<u32>().ok()?,
                value[8..10].parse::<u32>().ok()?,
            )
        }
        112 => {
            if value.len() != 8 || !value.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            (
                value[0..4].parse::<i32>().ok()?,
                value[4..6].parse::<u32>().ok()?,
                value[6..8].parse::<u32>().ok()?,
            )
        }
        113 => {
            // SQL Server style 113: `dd mon yyyy hh:mi:ss:mmm`.  DATE
            // conversion intentionally validates the complete timestamp but
            // returns only its calendar date, matching SQL Server.
            let (date, _) = normalize_tsql_style_113(value)?;
            return Some(date);
        }
        _ => return None,
    };
    let text = format!("{year:04}-{month:02}-{day:02}");
    parse_date_days(&text).map(|_| text)
}

fn normalize_tsql_style_113(value: &str) -> Option<(String, String)> {
    let mut parts = value.split_whitespace();
    let day = parts.next()?.parse::<u32>().ok()?;
    let month = match parts.next()?.to_ascii_lowercase().as_str() {
        "jan" => 1,
        "feb" => 2,
        "mar" => 3,
        "apr" => 4,
        "may" => 5,
        "jun" => 6,
        "jul" => 7,
        "aug" => 8,
        "sep" => 9,
        "oct" => 10,
        "nov" => 11,
        "dec" => 12,
        _ => return None,
    };
    let year = parts.next()?.parse::<i32>().ok()?;
    let time = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let mut fields = time.split(':');
    let hour = fields.next()?.parse::<u32>().ok()?;
    let minute = fields.next()?.parse::<u32>().ok()?;
    let second = fields.next()?.parse::<u32>().ok()?;
    let millis = fields.next()?.parse::<u32>().ok()?;
    if fields.next().is_some() || hour > 23 || minute > 59 || second > 59 || millis > 999 {
        return None;
    }
    let date = format!("{year:04}-{month:02}-{day:02}");
    parse_date_days(&date)?;
    Some((
        date,
        format!("{hour:02}:{minute:02}:{second:02}.{millis:03}"),
    ))
}

fn normalize_tsql_timestamp_literal(value: &str, style: u32) -> Option<String> {
    let value = value.trim();
    if style == 113 {
        let (date, time) = normalize_tsql_style_113(value)?;
        return Some(format!("{date} {time}"));
    }
    let date = normalize_tsql_date_literal(value, style)?;
    let time = match style {
        20 | 21 | 120 | 121 => value.get(10..)?.strip_prefix(' ')?.trim(),
        126 => value
            .get(10..)?
            .strip_prefix('T')
            .or_else(|| value.get(10..)?.strip_prefix(' '))?
            .trim(),
        _ => "00:00:00",
    };
    if time.is_empty() {
        return None;
    }
    Some(format!("{date} {time}"))
}

/// Normalize the bounded SQL Server TIME conversion styles into the
/// microsecond parser's canonical `HH:MM:SS[.mmm]` text.
fn normalize_tsql_time_literal(value: &str, style: u32) -> Option<String> {
    let value = value.trim();
    let (clock, fraction) = match style {
        8 | 108 => (value, None),
        114 => {
            let (clock, millis) = value.rsplit_once(':')?;
            (clock, Some(millis))
        }
        _ => return None,
    };
    let mut parts = clock.split(':');
    let hour = parts.next()?.parse::<u32>().ok()?;
    let minute = parts.next()?.parse::<u32>().ok()?;
    let second = parts.next()?.parse::<u32>().ok()?;
    if parts.next().is_some() || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let fraction = match fraction {
        None => String::new(),
        Some(millis) if millis.len() == 3 && millis.bytes().all(|byte| byte.is_ascii_digit()) => {
            format!(".{millis}")
        }
        Some(_) => return None,
    };
    Some(format!("{hour:02}:{minute:02}:{second:02}{fraction}"))
}

// Reuse the mergeable MAX_BY state with a validity key. Build the key from
// the evaluated array so a volatile argument is never evaluated twice.
fn arbitrary_argument(func: &ast::Function) -> Result<Expr> {
    let ast::FunctionArguments::List(list) = &func.args else {
        return Err(sql_err("expected one value expression"));
    };
    if func.over.is_some() || !list.clauses.is_empty() || list.args.len() != 1 {
        return Err(sql_err(
            "expected one unordered, non-window value expression",
        ));
    }
    let value = argument_expressions(func)
        .next()
        .ok_or_else(|| sql_err("expected one value expression"))?;
    let mut args = vec![ast_expr_to_expr(value)?];
    if let Some(filter) = &func.filter {
        args.push(ast_expr_to_expr(filter)?);
    }
    Ok(Expr::Function {
        name: "__KAVEON_ANY_PAIR".into(),
        args,
    })
}

/// Lower a supported aggregate `FILTER (WHERE predicate)` into the existing
/// null-preserving CASE expression. This keeps aggregate execution and merge
/// semantics unchanged: rows that fail the predicate contribute NULL, while
/// COUNT(*) receives a non-null constant only when the predicate is true.
/// Carry both inputs through the same projection, partition and filter mask.
fn paired_argument(func: &ast::Function, name: &str) -> Result<Expr> {
    let ast::FunctionArguments::List(list) = &func.args else {
        return Err(sql_err("paired aggregate requires two arguments"));
    };
    if func.over.is_some()
        || list.duplicate_treatment == Some(ast::DuplicateTreatment::Distinct)
        || !list.clauses.is_empty()
    {
        return Err(sql_err(
            "window, DISTINCT and ordered paired aggregates are unsupported",
        ));
    }
    let mut pair = argument_expressions(func)
        .map(|expr| {
            if matches!(
                name,
                "MULTIMAP_AGG" | "MAP_AGG" | "__KAVEON_HISTOGRAM_INPUT"
            ) {
                ast_projection_expr_to_expr(expr)
            } else {
                ast_expr_to_expr(expr)
            }
        })
        .collect::<Result<Vec<_>>>()?;
    if list.args.len() != 2 || pair.len() != 2 {
        return Err(sql_err("paired aggregate requires two arguments"));
    }
    if let Some(filter) = &func.filter {
        pair.push(ast_expr_to_expr(filter)?);
    }
    Ok(Expr::Function {
        name: if name == "__KAVEON_HISTOGRAM_INPUT" {
            "__KAVEON_HISTOGRAM_PAIR"
        } else if matches!(name, "MAP_AGG" | "MULTIMAP_AGG") {
            "__KAVEON_MAP_PAIR"
        } else if matches!(name, "MIN_BY" | "MAX_BY") {
            "__KAVEON_EXTREME_PAIR"
        } else {
            "__KAVEON_REGRESSION_PAIR"
        }
        .into(),
        args: pair,
    })
}

fn aggregate_filter_expr(name: &str, argument: Expr, filter: &ast::Expr) -> Result<Expr> {
    // Sketch aggregates consume non-null values, so lowering FILTER to a
    // null-preserving CASE is equivalent to filtering their input rows. A
    // column profile is different: it deliberately counts nulls and therefore
    // cannot inherit aggregate FILTER semantics through this lowering.
    if name == "COLUMN_STATISTICS" {
        return Err(sql_err(format!("FILTER is unsupported for {name}")));
    }
    let value = if matches!(argument, Expr::Star) {
        Expr::Literal(ScalarValue::Int64(1))
    } else {
        argument
    };
    Ok(Expr::Case {
        operand: None,
        when_then: vec![(ast_expr_to_expr(filter)?, value)],
        else_expr: Some(Box::new(Expr::Literal(ScalarValue::Null))),
    })
}

/// The first ARRAY_AGG FILTER contract accepts simple, deterministic
/// predicates that can be materialized as a BOOLEAN input column. Keep this
/// allowlist explicit: unsupported expression forms must fail during binding
/// instead of being silently rewritten to CASE/NULL.
fn supported_array_agg_filter(expr: &Expr) -> bool {
    match expr {
        Expr::Column(_) | Expr::Literal(ScalarValue::Bool(_)) => true,
        Expr::Literal(ScalarValue::Int64(_)) => true,
        Expr::Cast {
            data_type: CastTarget::Int32,
            expr,
        } => matches!(expr.as_ref(), Expr::Literal(ScalarValue::Int64(_))),
        Expr::BinaryOp {
            left,
            op:
                BinaryOp::Eq | BinaryOp::Ne | BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge,
            right,
        } => supported_array_agg_filter(left) && supported_array_agg_filter(right),
        Expr::And(left, right) | Expr::Or(left, right) => {
            supported_array_agg_filter(left) && supported_array_agg_filter(right)
        }
        Expr::Not(inner) | Expr::IsNull(inner) | Expr::IsNotNull(inner) => {
            supported_array_agg_filter(inner)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            supported_array_agg_filter(expr)
                && supported_array_agg_filter(low)
                && supported_array_agg_filter(high)
        }
        Expr::InList { expr, list, .. } => {
            supported_array_agg_filter(expr) && list.iter().all(supported_array_agg_filter)
        }
        _ => false,
    }
}

/// A percentile as written (`0.5`, `1`, `ARRAY[0.9, 0.99]`) with its
/// numbers as doubles: the form [`AggregateExpr::arguments`] renders, so a
/// projection's call and the aggregate it stands for are the same
/// expression.
fn normalise_fraction(expr: Expr) -> Expr {
    match expr {
        Expr::Cast {
            expr,
            data_type: CastTarget::Int32,
        } if matches!(expr.as_ref(), Expr::Literal(ScalarValue::Int64(_))) => {
            normalise_fraction(*expr)
        }
        Expr::Cast {
            expr,
            data_type: CastTarget::Float64,
        } => {
            if let Expr::Literal(ScalarValue::Utf8(text)) = expr.as_ref()
                && let Ok(value) = text.parse::<f64>()
            {
                return Expr::Literal(ScalarValue::Float64(value));
            }
            match expr.as_ref() {
                Expr::Literal(_) => normalise_fraction(*expr),
                _ => Expr::Cast {
                    expr,
                    data_type: CastTarget::Float64,
                },
            }
        }
        Expr::Literal(ScalarValue::Int64(value)) => {
            Expr::Literal(ScalarValue::Float64(value as f64))
        }
        Expr::Literal(ScalarValue::Decimal128 { value, scale, .. }) => Expr::Literal(
            ScalarValue::Float64(value as f64 / 10f64.powi(i32::from(scale))),
        ),
        Expr::Function { name, args } if name == "ARRAY" => Expr::Function {
            name,
            args: args.into_iter().map(normalise_fraction).collect(),
        },
        other => other,
    }
}

fn contains_aggregate_select_item(item: &ast::SelectItem) -> bool {
    match item {
        ast::SelectItem::UnnamedExpr(expr) | ast::SelectItem::ExprWithAlias { expr, .. } => {
            contains_aggregate_expr(expr)
        }
        _ => false,
    }
}

fn grouping_marker_name(column: &str) -> String {
    format!("__kaveon_grouping_{column}")
}

fn collect_grouping_columns_from_ast_expr(expr: &ast::Expr, out: &mut Vec<String>) -> Result<()> {
    match expr {
        ast::Expr::Function(func) => {
            let name = canonical_function_name(func);
            if name == "GROUPING" || name == "GROUPING_ID" {
                let ast::FunctionArguments::List(args) = &func.args else {
                    return Err(sql_err(format!("{name} requires grouping columns")));
                };
                if args.args.is_empty() {
                    return Err(sql_err(format!("{name} requires grouping columns")));
                }
                for argument in &args.args {
                    let ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(column)) = argument
                    else {
                        return Err(sql_err(format!(
                            "{name} currently requires column arguments"
                        )));
                    };
                    let Expr::Column(column) = ast_expr_to_expr(column)? else {
                        return Err(sql_err(format!(
                            "{name} currently requires column arguments"
                        )));
                    };
                    if !out.contains(&column) {
                        out.push(column);
                    }
                }
                return Ok(());
            }
            if let ast::FunctionArguments::List(args) = &func.args {
                for argument in &args.args {
                    if let ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(expr)) = argument {
                        collect_grouping_columns_from_ast_expr(expr, out)?;
                    }
                }
            }
            Ok(())
        }
        ast::Expr::BinaryOp { left, right, .. } => {
            collect_grouping_columns_from_ast_expr(left, out)?;
            collect_grouping_columns_from_ast_expr(right, out)
        }
        ast::Expr::UnaryOp { expr, .. }
        | ast::Expr::Nested(expr)
        | ast::Expr::Cast { expr, .. } => collect_grouping_columns_from_ast_expr(expr, out),
        ast::Expr::Case {
            operand,
            conditions,
            results,
            else_result,
        } => {
            if let Some(operand) = operand {
                collect_grouping_columns_from_ast_expr(operand, out)?;
            }
            for condition in conditions {
                collect_grouping_columns_from_ast_expr(condition, out)?;
            }
            for result in results {
                collect_grouping_columns_from_ast_expr(result, out)?;
            }
            if let Some(else_result) = else_result {
                collect_grouping_columns_from_ast_expr(else_result, out)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn argument_expressions(func: &ast::Function) -> impl Iterator<Item = &ast::Expr> {
    let args = match &func.args {
        ast::FunctionArguments::List(list) => list.args.as_slice(),
        _ => &[],
    };
    args.iter().filter_map(|argument| match argument {
        ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(expr))
        | ast::FunctionArg::Named {
            arg: ast::FunctionArgExpr::Expr(expr),
            ..
        } => Some(expr),
        _ => None,
    })
}

fn contains_aggregate_expr(expr: &ast::Expr) -> bool {
    match expr {
        ast::Expr::Function(func) => {
            if func.over.is_some() {
                return false;
            }
            is_aggregate_function(&canonical_function_name(func))
                || argument_expressions(func).any(contains_aggregate_expr)
        }
        ast::Expr::BinaryOp { left, right, .. } => {
            contains_aggregate_expr(left) || contains_aggregate_expr(right)
        }
        ast::Expr::UnaryOp { expr, .. } => contains_aggregate_expr(expr),
        ast::Expr::Nested(inner) => contains_aggregate_expr(inner),
        ast::Expr::Case {
            operand,
            conditions,
            results,
            else_result,
        } => {
            operand.as_ref().is_some_and(|e| contains_aggregate_expr(e))
                || conditions.iter().any(contains_aggregate_expr)
                || results.iter().any(contains_aggregate_expr)
                || else_result
                    .as_ref()
                    .is_some_and(|e| contains_aggregate_expr(e))
        }
        ast::Expr::Cast { expr, .. } => contains_aggregate_expr(expr),
        _ => false,
    }
}

fn contains_nested_aggregate_select_item(item: &ast::SelectItem) -> bool {
    match item {
        ast::SelectItem::UnnamedExpr(expr) | ast::SelectItem::ExprWithAlias { expr, .. } => {
            contains_nested_aggregate_expr(expr)
        }
        _ => false,
    }
}

fn contains_nested_aggregate_expr(expr: &ast::Expr) -> bool {
    match expr {
        ast::Expr::Function(func) => {
            let is_aggregate =
                func.over.is_none() && is_aggregate_function(&canonical_function_name(func));
            let nested_argument = match &func.args {
                ast::FunctionArguments::List(args) => {
                    args.args.iter().any(|argument| match argument {
                        ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(expr))
                        | ast::FunctionArg::Named {
                            arg: ast::FunctionArgExpr::Expr(expr),
                            ..
                        } => contains_aggregate_expr(expr),
                        _ => false,
                    })
                }
                _ => false,
            };
            if is_aggregate && nested_argument {
                return true;
            }
            match &func.args {
                ast::FunctionArguments::List(args) => {
                    args.args.iter().any(|argument| match argument {
                        ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(expr))
                        | ast::FunctionArg::Named {
                            arg: ast::FunctionArgExpr::Expr(expr),
                            ..
                        } => contains_nested_aggregate_expr(expr),
                        _ => false,
                    })
                }
                _ => false,
            }
        }
        ast::Expr::BinaryOp { left, right, .. } => {
            contains_nested_aggregate_expr(left) || contains_nested_aggregate_expr(right)
        }
        ast::Expr::UnaryOp { expr, .. }
        | ast::Expr::Nested(expr)
        | ast::Expr::Cast { expr, .. } => contains_nested_aggregate_expr(expr),
        ast::Expr::Case {
            operand,
            conditions,
            results,
            else_result,
        } => {
            operand
                .as_ref()
                .is_some_and(|expr| contains_nested_aggregate_expr(expr))
                || conditions.iter().any(contains_nested_aggregate_expr)
                || results.iter().any(contains_nested_aggregate_expr)
                || else_result
                    .as_ref()
                    .is_some_and(|expr| contains_nested_aggregate_expr(expr))
        }
        _ => false,
    }
}

fn collect_aggregates_from_select_item(
    item: &ast::SelectItem,
    out: &mut Vec<AggregateExpr>,
) -> Result<()> {
    match item {
        ast::SelectItem::UnnamedExpr(expr) | ast::SelectItem::ExprWithAlias { expr, .. } => {
            collect_aggregates_from_ast_expr(expr, out)
        }
        _ => Ok(()),
    }
}

fn collect_aggregates_from_ast_expr(expr: &ast::Expr, out: &mut Vec<AggregateExpr>) -> Result<()> {
    match expr {
        ast::Expr::Function(func) => {
            if func.over.is_some() {
                return Ok(());
            }
            let name = canonical_function_name(func);
            if is_aggregate_function(&name) {
                // A sketch needs a column and folds every value: no `*`,
                // no DISTINCT.
                let approximate = name.starts_with("APPROX_") || name == "COLUMN_STATISTICS";
                let arg = match &func.args {
                    ast::FunctionArguments::List(args) => {
                        if args.args.is_empty() {
                            Expr::Star
                        } else {
                            match &args.args[0] {
                                ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Wildcard) => {
                                    Expr::Star
                                }
                                ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(e)) => {
                                    ast_expr_to_expr(e)?
                                }
                                _ => return Err(sql_err("unsupported aggregate argument")),
                            }
                        }
                    }
                    _ => Expr::Star,
                };
                if approximate && matches!(arg, Expr::Star) {
                    return Err(sql_err(format!("{name} requires a column argument")));
                }
                let distinct = matches!(
                    &func.args,
                    ast::FunctionArguments::List(args)
                        if args.duplicate_treatment == Some(ast::DuplicateTreatment::Distinct)
                );
                if name == "MERGE"
                    && (matches!(arg, Expr::Star)
                        || !matches!(&func.args,ast::FunctionArguments::List(list) if list.args.len()==1 && list.clauses.is_empty()))
                {
                    return Err(KaveonError::FunctionNotFound(
                        "MERGE requires one HyperLogLog".into(),
                    ));
                }
                if distinct && matches!(arg, Expr::Star) {
                    return Err(sql_err(format!("{name}(DISTINCT *) is not supported")));
                }
                if matches!(
                    name.as_str(),
                    "HISTOGRAM" | "MAP_UNION" | "SKEWNESS" | "KURTOSIS" | "GEOMETRIC_MEAN"
                ) && (distinct
                    || matches!(arg, Expr::Star)
                    || !matches!(&func.args,ast::FunctionArguments::List(list) if list.args.len()==1 && list.clauses.is_empty()))
                {
                    return Err(sql_err(format!("{name} requires one non-distinct value")));
                }
                if distinct && approximate {
                    return Err(sql_err(format!("DISTINCT is not supported for {name}")));
                }
                if matches!(
                    name.as_str(),
                    "BITWISE_AND_AGG" | "BITWISE_OR_AGG" | "BITWISE_XOR_AGG"
                ) {
                    if matches!(arg, Expr::Star)
                        || !matches!(&func.args, ast::FunctionArguments::List(args) if args.args.len() == 1 && args.clauses.is_empty())
                    {
                        return Err(sql_err(format!("{name} requires one integer expression")));
                    }
                    // Repeated values do not affect AND/OR. XOR needs a global distinct set.
                    if distinct && name == "BITWISE_XOR_AGG" {
                        return Err(sql_err("DISTINCT is not supported for BITWISE_XOR_AGG"));
                    }
                }
                let array_agg_order = if name == "ARRAY_AGG" {
                    let ast::FunctionArguments::List(args) = &func.args else {
                        return Err(sql_err("ARRAY_AGG requires exactly one value expression"));
                    };
                    if args.args.len() != 1 {
                        return Err(sql_err("ARRAY_AGG requires exactly one value expression"));
                    }
                    let clauses = args
                        .clauses
                        .iter()
                        .filter_map(|clause| match clause {
                            ast::FunctionArgumentClause::OrderBy(order_by) => Some(order_by),
                            _ => None,
                        })
                        .collect::<Vec<_>>();
                    if clauses.len() > 1 {
                        return Err(sql_err("ARRAY_AGG accepts one ORDER BY clause"));
                    }
                    let mut keys = Vec::new();
                    if let Some(order_by) = clauses.first() {
                        keys = order_by
                            .iter()
                            .map(|order| {
                                Ok((
                                    ast_expr_to_expr(&order.expr)?,
                                    !matches!(order.asc, Some(false)),
                                    order
                                        .nulls_first
                                        .unwrap_or(matches!(order.asc, Some(false))),
                                ))
                            })
                            .collect::<Result<Vec<_>>>()?;
                    }
                    if distinct && keys.iter().any(|(key, _, _)| key != &arg) {
                        return Err(sql_err(
                            "ARRAY_AGG(DISTINCT ...) ORDER BY expressions must match its value",
                        ));
                    }
                    Some(keys)
                } else {
                    None
                };
                let array_agg_filter = if name == "ARRAY_AGG" {
                    func.filter
                        .as_ref()
                        .map(|filter| ast_expr_to_expr(filter))
                        .transpose()?
                        .map(|filter| {
                            if supported_array_agg_filter(&filter) {
                                Ok(filter)
                            } else {
                                Err(sql_err(
                                    "ARRAY_AGG FILTER supports only column predicates, comparisons, AND/OR/NOT, IS NULL, BETWEEN, and IN",
                                ))
                            }
                        })
                        .transpose()?
                } else {
                    None
                };
                let arg = if name == "COUNT_IF" {
                    if matches!(&arg, Expr::Star) {
                        return Err(sql_err("COUNT_IF requires a boolean argument"));
                    }
                    let condition = if let Some(filter) = &func.filter {
                        Expr::And(Box::new(arg.clone()), Box::new(ast_expr_to_expr(filter)?))
                    } else {
                        arg.clone()
                    };
                    Expr::Case {
                        operand: None,
                        when_then: vec![(condition, Expr::Literal(ScalarValue::Int64(1)))],
                        else_expr: Some(Box::new(Expr::Literal(ScalarValue::Null))),
                    }
                } else if matches!(
                    name.as_str(),
                    "CORR"
                        | "COVAR_POP"
                        | "COVAR_SAMP"
                        | "MAP_AGG"
                        | "MULTIMAP_AGG"
                        | "__KAVEON_HISTOGRAM_INPUT"
                        | "MIN_BY"
                        | "MAX_BY"
                        | "REGR_SLOPE"
                        | "REGR_INTERCEPT"
                ) {
                    paired_argument(func, &name)?
                } else if matches!(name.as_str(), "ANY_VALUE" | "ARBITRARY") {
                    arbitrary_argument(func)?
                } else if name == "ARRAY_AGG" {
                    arg
                } else if let Some(filter) = &func.filter {
                    aggregate_filter_expr(&name, arg, filter)?
                } else {
                    arg
                };
                let agg = match name.as_str() {
                    "COUNT" | "COUNT_IF" => AggregateExpr::Count {
                        expr: arg,
                        distinct,
                    },
                    "SUM" => AggregateExpr::Sum {
                        expr: arg,
                        distinct,
                    },
                    "AVG" => AggregateExpr::Avg {
                        expr: arg,
                        distinct,
                    },
                    "STDDEV_POP" => AggregateExpr::StddevPop {
                        expr: arg,
                        distinct,
                    },
                    "STDDEV_SAMP" => AggregateExpr::StddevSamp {
                        expr: arg,
                        distinct,
                    },
                    "VAR_POP" => AggregateExpr::VariancePop {
                        expr: arg,
                        distinct,
                    },
                    "VAR_SAMP" => AggregateExpr::VarianceSamp {
                        expr: arg,
                        distinct,
                    },
                    "STRING_AGG" => {
                        let ast::FunctionArguments::List(args) = &func.args else {
                            return Err(sql_err(
                                "STRING_AGG/LISTAGG requires a value and optional separator",
                            ));
                        };
                        if !(1..=2).contains(&args.args.len()) {
                            return Err(sql_err(
                                "STRING_AGG/LISTAGG requires a value and optional separator",
                            ));
                        }
                        let delimiter = match args.args.get(1) {
                            None => Expr::Literal(ScalarValue::Utf8(String::new())),
                            Some(ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(
                                ast::Expr::Value(value),
                            ))) => ast_value_to_expr(value)?,
                            Some(_) => {
                                return Err(sql_err(
                                    "STRING_AGG/LISTAGG separator must be a literal",
                                ));
                            }
                        };
                        let Expr::Literal(ScalarValue::Utf8(separator)) = &delimiter else {
                            return Err(sql_err(
                                "STRING_AGG/LISTAGG separator must be a text literal",
                            ));
                        };
                        if separator.len() > 64 * 1024 {
                            return Err(sql_err(
                                "STRING_AGG/LISTAGG separator exceeds the 64 KiB limit",
                            ));
                        }
                        let order_desc = if func.within_group.is_empty() {
                            None
                        } else if func.within_group.len() == 1 {
                            let order = &func.within_group[0];
                            if ast_expr_to_expr(&order.expr)? != arg {
                                return Err(sql_err(
                                    "STRING_AGG/LISTAGG WITHIN GROUP may order only by its value expression",
                                ));
                            }
                            if order.nulls_first.is_some() {
                                return Err(sql_err(
                                    "STRING_AGG/LISTAGG WITHIN GROUP does not support explicit NULLS placement",
                                ));
                            }
                            Some(matches!(order.asc, Some(false)))
                        } else {
                            return Err(sql_err(
                                "STRING_AGG/LISTAGG WITHIN GROUP supports exactly one value order key",
                            ));
                        };
                        AggregateExpr::StringAgg {
                            expr: arg,
                            delimiter,
                            distinct,
                            order_desc,
                        }
                    }
                    "ARRAY_AGG" => AggregateExpr::ArrayAgg {
                        expr: arg,
                        distinct,
                        order_by: array_agg_order.unwrap_or_default(),
                        filter: array_agg_filter,
                        output_alias: None,
                    },
                    "MIN" => AggregateExpr::Min(arg),
                    "MAX" => AggregateExpr::Max(arg),
                    "BITWISE_AND_AGG" => AggregateExpr::BitwiseAnd(arg),
                    "BITWISE_OR_AGG" => AggregateExpr::BitwiseOr(arg),
                    "BITWISE_XOR_AGG" => AggregateExpr::BitwiseXor(arg),
                    "HISTOGRAM" => AggregateExpr::Histogram(arg),
                    "MAP_AGG" => AggregateExpr::MapAgg(arg),
                    "MAP_UNION" => AggregateExpr::MapUnion(arg),
                    "MULTIMAP_AGG" | "__KAVEON_HISTOGRAM_INPUT" => AggregateExpr::MultimapAgg(arg),
                    "MIN_BY" => AggregateExpr::MinBy(arg),
                    "MAX_BY" | "ANY_VALUE" | "ARBITRARY" => AggregateExpr::MaxBy(arg),
                    "CORR" => AggregateExpr::Corr(arg),
                    "COVAR_POP" => AggregateExpr::CovarPop(arg),
                    "COVAR_SAMP" => AggregateExpr::CovarSamp(arg),
                    "GEOMETRIC_MEAN" => AggregateExpr::GeometricMean(arg),
                    "SKEWNESS" => AggregateExpr::Skewness(arg),
                    "KURTOSIS" => AggregateExpr::Kurtosis(arg),
                    "REGR_SLOPE" => AggregateExpr::RegrSlope(arg),
                    "REGR_INTERCEPT" => AggregateExpr::RegrIntercept(arg),
                    "BOOL_AND" => AggregateExpr::BoolAnd(arg),
                    "BOOL_OR" => AggregateExpr::BoolOr(arg),
                    "EVERY" => AggregateExpr::Every(arg),
                    "APPROX_COUNT_DISTINCT" => {
                        let (expr, max_error) = distinct_argument(func, arg)?;
                        AggregateExpr::ApproxDistinct {
                            expr,
                            as_count: false,
                            max_error,
                        }
                    }
                    "APPROX_PERCENTILE" => approx_percentile_call(func, arg)?,
                    "APPROX_MOST_FREQUENT" => approx_most_frequent_call(func)?,
                    "APPROX_COUNT_DISTINCT_STATE" => AggregateExpr::ApproxDistinctState(arg),
                    "APPROX_SET" => AggregateExpr::ApproxSet(arg),
                    "MERGE" => AggregateExpr::MergeHll(arg),
                    "COLUMN_STATISTICS" => AggregateExpr::ColumnStatistics(arg),
                    _ => unreachable!(),
                };
                out.push(agg);
            } else {
                for argument in argument_expressions(func) {
                    collect_aggregates_from_ast_expr(argument, out)?;
                }
            }
            Ok(())
        }
        ast::Expr::BinaryOp { left, right, .. } => {
            collect_aggregates_from_ast_expr(left, out)?;
            collect_aggregates_from_ast_expr(right, out)
        }
        ast::Expr::UnaryOp { expr, .. } => collect_aggregates_from_ast_expr(expr, out),
        ast::Expr::Nested(inner) => collect_aggregates_from_ast_expr(inner, out),
        ast::Expr::Case {
            operand,
            conditions,
            results,
            else_result,
        } => {
            if let Some(op) = operand {
                collect_aggregates_from_ast_expr(op, out)?;
            }
            for c in conditions {
                collect_aggregates_from_ast_expr(c, out)?;
            }
            for r in results {
                collect_aggregates_from_ast_expr(r, out)?;
            }
            if let Some(e) = else_result {
                collect_aggregates_from_ast_expr(e, out)?;
            }
            Ok(())
        }
        ast::Expr::Cast { expr, .. } => collect_aggregates_from_ast_expr(expr, out),
        _ => Ok(()),
    }
}

/// A function's upper-case name, Trino's `APPROX_DISTINCT` as
/// `APPROX_COUNT_DISTINCT`.
fn canonical_function_name(func: &ast::Function) -> String {
    let name = func.name.to_string().to_uppercase();
    match name.as_str() {
        "STDDEV" => "STDDEV_SAMP".to_owned(),
        "VARIANCE" => "VAR_SAMP".to_owned(),
        "APPROX_DISTINCT" => "APPROX_COUNT_DISTINCT".to_owned(),
        // Trino exposes this array function as NGRAMS; retain the existing
        // ARRAY_NGRAMS executor implementation as the canonical Engine name.
        "NGRAMS" => "ARRAY_NGRAMS".to_owned(),
        // Keep SQL Server ISNULL distinct from COALESCE. Both are
        // null-coalescing functions, but ISNULL has exactly two arguments and
        // preserves the first argument's type; silently rewriting it obscures
        // that bounded T-SQL contract.
        "DATEADD" => "DATE_ADD".to_owned(),
        // SQL Server 2022's DATETRUNC has the same bounded two-argument
        // calendar contract as the Engine's DATE_TRUNC path.
        "DATETRUNC" => "DATE_TRUNC".to_owned(),
        "DATEDIFF" | "DATEDIFF_BIG" => "DATE_DIFF".to_owned(),
        // Keep SQL Server DATEPART distinct from Trino DATE_PART so its
        // weekday aliases can use SQL Server's DATEFIRST 7 numbering
        // (Sunday=1..Saturday=7) without changing generic Trino semantics.
        "DATEPART" => "DATE_PART_TSQL".to_owned(),
        "DATEPART_DATEFIRST_1" => "DATE_PART_TSQL_1".to_owned(),
        "DATEPART_DATEFIRST_2" => "DATE_PART_TSQL_2".to_owned(),
        "DATEPART_DATEFIRST_3" => "DATE_PART_TSQL_3".to_owned(),
        "DATEPART_DATEFIRST_4" => "DATE_PART_TSQL_4".to_owned(),
        "DATEPART_DATEFIRST_5" => "DATE_PART_TSQL_5".to_owned(),
        "DATEPART_DATEFIRST_6" => "DATE_PART_TSQL_6".to_owned(),
        "DATEPART_DATEFIRST_7" => "DATE_PART_TSQL_7".to_owned(),
        // Scalar week and weekday functions follow ISO rules independently of DATEFIRST.
        "YEAR" | "MONTH" | "DAY" | "DAY_OF_MONTH" | "DAY_OF_WEEK" | "DOW" | "DAY_OF_YEAR"
        | "DOY" | "WEEK" | "WEEK_OF_YEAR" | "YEAR_OF_WEEK" | "YOW" | "QUARTER" | "HOUR"
        | "MINUTE" | "SECOND" | "MILLISECOND" | "TO_MILLISECONDS" | "TIMEZONE_HOUR"
        | "TIMEZONE_MINUTE" => "DATE_PART_SCALAR".to_owned(),
        "DATENAME" => "DATE_NAME".to_owned(),
        "DATEFROMPARTS" => "DATE_FROM_PARTS".to_owned(),
        // SQL-standard/Trino LISTAGG shares the bounded STRING_AGG state.
        // Overflow clauses remain outside this alias and fail closed rather
        // than being silently ignored.
        "LISTAGG" => "STRING_AGG".to_owned(),
        "DATETIMEFROMPARTS" => "DATETIME_FROM_PARTS".to_owned(),
        "DATETIME2FROMPARTS" => "DATETIME2_FROM_PARTS".to_owned(),
        "DATETIMEOFFSETFROMPARTS" => "DATETIMEOFFSET_FROM_PARTS".to_owned(),
        "TIMEFROMPARTS" => "TIME_FROM_PARTS".to_owned(),
        "SMALLDATETIMEFROMPARTS" => "SMALLDATETIME_FROM_PARTS".to_owned(),
        "ISDATE" => "IS_DATE".to_owned(),
        "ISNUMERIC" => "IS_NUMERIC".to_owned(),
        // SQL Server's bounded text-validation predicate.
        "ISJSON" => "IS_JSON".to_owned(),
        // SQL Server's REPLICATE has the same bounded string semantics as
        // the Engine's UTF-8 REPEAT path; canonicalize it before expression
        // planning so local and distributed evaluation share one operator.
        "REPLICATE" => "REPEAT".to_owned(),
        // SQL Server FORMAT over temporal values shares the Engine's bounded
        // date-formatting path. Numeric/culture variants remain rejected by
        // the evaluator rather than being silently approximated.
        "FORMAT" => "TO_CHAR".to_owned(),
        "GETDATE" | "GETUTCDATE" | "SYSDATETIME" | "SYSUTCDATETIME" => {
            "CURRENT_TIMESTAMP".to_owned()
        }
        // SQL Server's COUNT_BIG has the same row semantics as COUNT for
        // Kaveon's 64-bit result representation. Canonicalize it before
        // aggregate discovery so local and distributed plans share the same
        // mergeable count state.
        "COUNT_BIG" => "COUNT".to_owned(),
        _ => name,
    }
}

const DEFAULT_DISTINCT_ERROR: f64 = 0.023;
fn distinct_argument(func: &ast::Function, arg: Expr) -> Result<(Expr, Option<f64>)> {
    let ast::FunctionArguments::List(args) = &func.args else {
        return Err(sql_err("APPROX_DISTINCT requires a value"));
    };
    if args.args.len() == 1 {
        return Ok((
            arg,
            func.name
                .to_string()
                .eq_ignore_ascii_case("APPROX_DISTINCT")
                .then_some(DEFAULT_DISTINCT_ERROR),
        ));
    }
    let [
        _,
        ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(second)),
    ] = args.args.as_slice()
    else {
        return Err(sql_err(
            "APPROX_DISTINCT takes a value and an optional standard error",
        ));
    };
    match normalise_fraction(ast_expr_to_expr(second)?) {
        Expr::Literal(ScalarValue::Float64(error)) => Ok((arg, Some(error))),
        Expr::Literal(ScalarValue::Null) => Ok((Expr::Literal(ScalarValue::Null), None)),
        _ => Err(sql_err(
            "APPROX_DISTINCT requires a constant standard error",
        )),
    }
}

fn approx_most_frequent_call(func: &ast::Function) -> Result<AggregateExpr> {
    let ast::FunctionArguments::List(args) = &func.args else {
        return Err(sql_err(
            "APPROX_MOST_FREQUENT requires buckets, a value, and capacity",
        ));
    };
    if args.args.len() != 3 {
        return Err(sql_err(
            "APPROX_MOST_FREQUENT requires buckets, a value, and capacity",
        ));
    }
    let expression = |index: usize| match &args.args[index] {
        ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(expr)) => Ok(expr),
        _ => Err(sql_err(
            "APPROX_MOST_FREQUENT requires positional expressions",
        )),
    };
    let integer_constant = |mut expr: &ast::Expr, label: &str| -> Result<u32> {
        loop {
            expr = match expr {
                ast::Expr::Nested(inner) => inner,
                ast::Expr::Cast { expr: inner, .. } => inner,
                _ => break,
            };
        }
        let value = match expr {
            ast::Expr::Value(ast::Value::Number(value, _)) => {
                value.parse::<i64>().map_err(|_| {
                    sql_err(format!(
                        "APPROX_MOST_FREQUENT {label} must be a BIGINT constant"
                    ))
                })?
            }
            ast::Expr::UnaryOp {
                op: ast::UnaryOperator::Minus,
                expr,
            } => match expr.as_ref() {
                ast::Expr::Value(ast::Value::Number(value, _)) => value
                    .parse::<i64>()
                    .map_err(|_| {
                        sql_err(format!(
                            "APPROX_MOST_FREQUENT {label} must be a BIGINT constant"
                        ))
                    })?
                    .checked_neg()
                    .ok_or_else(|| {
                        sql_err(format!("APPROX_MOST_FREQUENT {label} is out of range"))
                    })?,
                _ => {
                    return Err(sql_err(format!(
                        "APPROX_MOST_FREQUENT {label} must be a BIGINT constant"
                    )));
                }
            },
            _ => {
                return Err(sql_err(format!(
                    "APPROX_MOST_FREQUENT {label} must be a BIGINT constant"
                )));
            }
        };
        u32::try_from(value).map_err(|_| {
            KaveonError::InvalidFunctionArgument(format!(
                "APPROX_MOST_FREQUENT {label} must be a positive BIGINT"
            ))
        })
    };
    let buckets = integer_constant(expression(0)?, "bucket count")?;
    let mut expr = ast_expr_to_expr(expression(1)?)?;
    if let Some(filter) = &func.filter {
        expr = aggregate_filter_expr("APPROX_MOST_FREQUENT", expr, filter)?;
    }
    let capacity = integer_constant(expression(2)?, "capacity")?;
    let config = ApproxMostFrequentConfig { buckets, capacity };
    config.validate()?;
    Ok(AggregateExpr::ApproxMostFrequent { expr, config })
}

/// Keep the weighted input together through aggregate argument projection.
/// FILTER has already been applied to the value in both lowering paths.
fn approx_percentile_call(func: &ast::Function, value: Expr) -> Result<AggregateExpr> {
    let ast::FunctionArguments::List(args) = &func.args else {
        return Err(sql_err(
            "APPROX_PERCENTILE requires a column and a percentile",
        ));
    };

    if !(2..=4).contains(&args.args.len()) {
        return Err(sql_err(
            "APPROX_PERCENTILE takes a value, optional weight, and one percentile or ARRAY[…] of percentiles, with optional accuracy for weighted inputs",
        ));
    }
    let argument = |index: usize| match &args.args[index] {
        ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(expr)) => Ok(expr),
        _ => Err(sql_err("APPROX_PERCENTILE requires positional expressions")),
    };
    let (expr, percentile) = if args.args.len() == 2 {
        (value, argument(1)?)
    } else {
        let mut inputs = vec![value, ast_expr_to_expr(argument(1)?)?];
        if args.args.len() == 4 {
            inputs.push(normalise_fraction(ast_expr_to_expr(argument(3)?)?));
        }
        let weighted = Expr::Function {
            name: "__KAVEON_WEIGHTED_PERCENTILE".into(),
            args: inputs,
        };
        (weighted, argument(2)?)
    };
    if matches!(percentile, ast::Expr::Value(ast::Value::Null)) {
        return Err(kaveon_core::KaveonError::AmbiguousFunctionCall(
            "APPROX_PERCENTILE expects a fraction or an array of fractions".into(),
        ));
    }
    let fraction = |expr: &ast::Expr| -> Result<f64> {
        if matches!(expr, ast::Expr::Value(ast::Value::Null)) {
            return Err(kaveon_core::KaveonError::InvalidFunctionArgument(
                "APPROX_PERCENTILE fractions cannot contain NULL".into(),
            ));
        }
        let (negative, expr) = match expr {
            ast::Expr::UnaryOp {
                op: ast::UnaryOperator::Minus,
                expr,
            } => (true, expr.as_ref()),
            other => (false, other),
        };
        let Expr::Literal(ScalarValue::Float64(value)) =
            normalise_fraction(ast_expr_to_expr(expr)?)
        else {
            return Err(sql_err(
                "APPROX_PERCENTILE percentiles must be numeric constants",
            ));
        };
        Ok(if negative { -value } else { value })
    };
    let percentiles = match percentile {
        ast::Expr::Array(array) => Percentiles {
            fractions: array.elem.iter().map(fraction).collect::<Result<_>>()?,
            list: true,
        },
        other => Percentiles {
            fractions: vec![fraction(other)?],
            list: false,
        },
    };
    percentiles.validate()?;
    Ok(AggregateExpr::ApproxPercentile { expr, percentiles })
}

fn collect_window_exprs(select: &ast::Select) -> Result<Vec<Expr>> {
    let mut window_exprs = Vec::new();
    for item in &select.projection {
        match item {
            ast::SelectItem::UnnamedExpr(expr) | ast::SelectItem::ExprWithAlias { expr, .. } => {
                collect_windows_from_ast_expr(expr, &mut window_exprs)?;
            }
            _ => {}
        }
    }
    if let Some(qualify) = &select.qualify {
        collect_windows_from_ast_expr(qualify, &mut window_exprs)?;
    }
    Ok(window_exprs)
}

fn collect_windows_from_ast_expr(expr: &ast::Expr, out: &mut Vec<Expr>) -> Result<()> {
    match expr {
        ast::Expr::Function(func) if func.over.is_some() => {
            out.push(ast_function_to_expr(func)?);
            Ok(())
        }
        ast::Expr::BinaryOp { left, right, .. } => {
            collect_windows_from_ast_expr(left, out)?;
            collect_windows_from_ast_expr(right, out)
        }
        ast::Expr::Nested(inner)
        | ast::Expr::Cast { expr: inner, .. }
        | ast::Expr::UnaryOp { expr: inner, .. } => collect_windows_from_ast_expr(inner, out),
        ast::Expr::Case {
            operand,
            conditions,
            results,
            else_result,
        } => {
            if let Some(op) = operand {
                collect_windows_from_ast_expr(op, out)?;
            }
            for c in conditions {
                collect_windows_from_ast_expr(c, out)?;
            }
            for r in results {
                collect_windows_from_ast_expr(r, out)?;
            }
            if let Some(e) = else_result {
                collect_windows_from_ast_expr(e, out)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn ast_date_field_to_date_field(field: &ast::DateTimeField) -> Result<DateField> {
    match field {
        ast::DateTimeField::Year => Ok(DateField::Year),
        ast::DateTimeField::Month => Ok(DateField::Month),
        ast::DateTimeField::Day => Ok(DateField::Day),
        ast::DateTimeField::Hour => Ok(DateField::Hour),
        ast::DateTimeField::Minute => Ok(DateField::Minute),
        ast::DateTimeField::Second => Ok(DateField::Second),
        ast::DateTimeField::Dow => Ok(DateField::DayOfWeek),
        ast::DateTimeField::Doy => Ok(DateField::DayOfYear),
        ast::DateTimeField::Quarter => Ok(DateField::Quarter),
        ast::DateTimeField::Week(_) => Ok(DateField::Week),
        ast::DateTimeField::Epoch => Ok(DateField::Epoch),
        other => Err(sql_err(format!("unsupported EXTRACT field: {other}"))),
    }
}

fn ast_window_frame(frame: &ast::WindowFrame) -> Result<WindowFrame> {
    let units = match frame.units {
        ast::WindowFrameUnits::Rows => WindowFrameUnits::Rows,
        ast::WindowFrameUnits::Range => WindowFrameUnits::Range,
        ast::WindowFrameUnits::Groups => WindowFrameUnits::Groups,
    };
    let start = ast_window_frame_bound(&frame.start_bound)?;
    let end = frame
        .end_bound
        .as_ref()
        .map(ast_window_frame_bound)
        .transpose()?
        .unwrap_or(WindowFrameBound::CurrentRow);
    Ok(WindowFrame { units, start, end })
}

fn ast_window_frame_bound(bound: &ast::WindowFrameBound) -> Result<WindowFrameBound> {
    fn interval_offset(expr: &ast::Expr) -> Result<Option<(ast::DateTimeField, u64, bool)>> {
        let ast::Expr::Interval(interval) = expr else {
            return Ok(None);
        };
        let Some(field) = interval.leading_field.clone() else {
            return Err(sql_err("temporal RANGE offset requires an INTERVAL unit"));
        };
        if interval.last_field.is_some()
            || !matches!(
                field,
                ast::DateTimeField::Day
                    | ast::DateTimeField::Month
                    | ast::DateTimeField::Year
                    | ast::DateTimeField::Second
                    | ast::DateTimeField::Millisecond
                    | ast::DateTimeField::Milliseconds
                    | ast::DateTimeField::Microsecond
                    | ast::DateTimeField::Microseconds
                    | ast::DateTimeField::Nanosecond
                    | ast::DateTimeField::Nanoseconds
            )
        {
            return Err(sql_err(
                "temporal RANGE offsets support INTERVAL DAY/MONTH/YEAR for DATE or fixed-unit SECOND/MILLISECOND/MICROSECOND/NANOSECOND for TIMESTAMP",
            ));
        }
        let ast::Expr::Value(ast::Value::SingleQuotedString(value)) = interval.value.as_ref()
        else {
            return Err(sql_err(
                "temporal RANGE INTERVAL offset must be a string literal",
            ));
        };
        if matches!(
            field,
            ast::DateTimeField::Second
                | ast::DateTimeField::Millisecond
                | ast::DateTimeField::Milliseconds
                | ast::DateTimeField::Microsecond
                | ast::DateTimeField::Microseconds
                | ast::DateTimeField::Nanosecond
                | ast::DateTimeField::Nanoseconds
        ) {
            let (whole, fraction) = value
                .split_once('.')
                .map_or((value.as_str(), None), |(whole, fraction)| {
                    (whole, Some(fraction))
                });
            let whole = whole
                .parse::<u64>()
                .map_err(|_| sql_err(format!("invalid temporal RANGE INTERVAL offset: {value}")))?;
            let Some(fraction) = fraction else {
                if field == ast::DateTimeField::Second {
                    return Ok(Some((field, whole, false)));
                }
                let multiplier = match field {
                    ast::DateTimeField::Millisecond | ast::DateTimeField::Milliseconds => 1_000_000,
                    ast::DateTimeField::Microsecond | ast::DateTimeField::Microseconds => 1_000,
                    ast::DateTimeField::Nanosecond | ast::DateTimeField::Nanoseconds => 1,
                    _ => unreachable!(),
                };
                let nanos = whole.checked_mul(multiplier).ok_or_else(|| {
                    sql_err(format!("temporal RANGE INTERVAL offset overflows: {value}"))
                })?;
                return Ok(Some((field, nanos, false)));
            };
            if field != ast::DateTimeField::Second {
                return Err(sql_err(
                    "fractional RANGE intervals are supported only with INTERVAL SECOND",
                ));
            }
            if fraction.is_empty()
                || fraction.len() > 9
                || !fraction.bytes().all(|byte| byte.is_ascii_digit())
            {
                return Err(sql_err(format!(
                    "temporal RANGE SECOND interval supports at most 9 fractional digits: {value}"
                )));
            }
            let nanos = fraction
                .parse::<u64>()
                .map_err(|_| sql_err(format!("invalid temporal RANGE INTERVAL offset: {value}")))?
                .checked_mul(10u64.pow(9 - fraction.len() as u32))
                .and_then(|fraction| {
                    whole
                        .checked_mul(1_000_000_000)
                        .and_then(|whole| whole.checked_add(fraction))
                })
                .ok_or_else(|| {
                    sql_err(format!("temporal RANGE INTERVAL offset overflows: {value}"))
                })?;
            return Ok(Some((field, nanos, true)));
        }
        let amount = value
            .parse::<u64>()
            .map_err(|_| sql_err(format!("invalid temporal RANGE INTERVAL offset: {value}")))?;
        Ok(Some((field, amount, false)))
    }

    match bound {
        ast::WindowFrameBound::CurrentRow => Ok(WindowFrameBound::CurrentRow),
        ast::WindowFrameBound::Preceding(None) => Ok(WindowFrameBound::UnboundedPreceding),
        ast::WindowFrameBound::Preceding(Some(expr)) => match expr.as_ref() {
            expr if interval_offset(expr)?.is_some() => {
                let (field, amount, fractional) = interval_offset(expr)?.unwrap();
                Ok(match field {
                    ast::DateTimeField::Day => WindowFrameBound::PrecedingDays(amount),
                    ast::DateTimeField::Month => WindowFrameBound::PrecedingMonths(amount),
                    ast::DateTimeField::Year => {
                        WindowFrameBound::PrecedingMonths(amount.checked_mul(12).ok_or_else(
                            || sql_err("temporal RANGE YEAR interval overflows month count"),
                        )?)
                    }
                    ast::DateTimeField::Second if fractional => {
                        WindowFrameBound::PrecedingNanos(amount)
                    }
                    ast::DateTimeField::Second => WindowFrameBound::PrecedingSeconds(amount),
                    ast::DateTimeField::Millisecond
                    | ast::DateTimeField::Milliseconds
                    | ast::DateTimeField::Microsecond
                    | ast::DateTimeField::Microseconds
                    | ast::DateTimeField::Nanosecond
                    | ast::DateTimeField::Nanoseconds => WindowFrameBound::PrecedingNanos(amount),
                    _ => unreachable!(),
                })
            }
            ast::Expr::Value(v) => match v {
                ast::Value::Number(n, _) => n
                    .parse::<u64>()
                    .map(WindowFrameBound::Preceding)
                    .map_err(|_| sql_err(format!("invalid frame offset: {n}"))),
                _ => Err(sql_err("frame offset must be a number")),
            },
            _ => Err(sql_err("frame offset must be a literal")),
        },
        ast::WindowFrameBound::Following(None) => Ok(WindowFrameBound::UnboundedFollowing),
        ast::WindowFrameBound::Following(Some(expr)) => match expr.as_ref() {
            expr if interval_offset(expr)?.is_some() => {
                let (field, amount, fractional) = interval_offset(expr)?.unwrap();
                Ok(match field {
                    ast::DateTimeField::Day => WindowFrameBound::FollowingDays(amount),
                    ast::DateTimeField::Month => WindowFrameBound::FollowingMonths(amount),
                    ast::DateTimeField::Year => {
                        WindowFrameBound::FollowingMonths(amount.checked_mul(12).ok_or_else(
                            || sql_err("temporal RANGE YEAR interval overflows month count"),
                        )?)
                    }
                    ast::DateTimeField::Second if fractional => {
                        WindowFrameBound::FollowingNanos(amount)
                    }
                    ast::DateTimeField::Second => WindowFrameBound::FollowingSeconds(amount),
                    ast::DateTimeField::Millisecond
                    | ast::DateTimeField::Milliseconds
                    | ast::DateTimeField::Microsecond
                    | ast::DateTimeField::Microseconds
                    | ast::DateTimeField::Nanosecond
                    | ast::DateTimeField::Nanoseconds => WindowFrameBound::FollowingNanos(amount),
                    _ => unreachable!(),
                })
            }
            ast::Expr::Value(v) => match v {
                ast::Value::Number(n, _) => n
                    .parse::<u64>()
                    .map(WindowFrameBound::Following)
                    .map_err(|_| sql_err(format!("invalid frame offset: {n}"))),
                _ => Err(sql_err("frame offset must be a number")),
            },
            _ => Err(sql_err("frame offset must be a literal")),
        },
    }
}

fn validate_uncorrelated(plan: &LogicalPlan) -> Result<()> {
    fn visit<'a>(
        plan: &'a LogicalPlan,
        relations: &mut Vec<String>,
        expressions: &mut Vec<&'a Expr>,
    ) {
        match plan {
            LogicalPlan::Scan { table, alias, .. } => {
                relations.push(alias.clone().unwrap_or_else(|| table.clone()));
                if alias.is_none() {
                    relations.push(table.rsplit('.').next().unwrap().to_owned());
                }
            }
            LogicalPlan::Unnest {
                expressions: values,
                ..
            } => expressions.extend(values),
            LogicalPlan::Filter { input, predicate } => {
                expressions.push(predicate);
                visit(input, relations, expressions);
            }
            LogicalPlan::Project { input, columns } => {
                expressions.extend(columns);
                visit(input, relations, expressions);
            }
            LogicalPlan::Sort { input, order_by } => {
                expressions.extend(order_by.iter().map(|(e, _, _)| e));
                visit(input, relations, expressions);
            }
            LogicalPlan::Window {
                input,
                window_exprs,
            } => {
                expressions.extend(window_exprs);
                visit(input, relations, expressions);
            }
            LogicalPlan::Aggregate {
                input,
                group_by,
                aggregates,
            } => {
                expressions.extend(group_by);
                expressions.extend(aggregates.iter().map(AggregateExpr::argument));
                expressions.extend(
                    aggregates
                        .iter()
                        .flat_map(AggregateExpr::ordering_expressions),
                );
                visit(input, relations, expressions);
            }
            LogicalPlan::Limit { input, .. }
            | LogicalPlan::Offset { input, .. }
            | LogicalPlan::Distinct { input } => visit(input, relations, expressions),
            LogicalPlan::Union { inputs, .. } => {
                for input in inputs {
                    visit(input, relations, expressions);
                }
            }
            LogicalPlan::Join {
                left,
                right,
                condition,
                ..
            } => {
                expressions.extend(condition);
                visit(left, relations, expressions);
                visit(right, relations, expressions);
            }
            LogicalPlan::SemiJoin {
                left,
                right,
                left_key,
                right_key,
                residual,
            }
            | LogicalPlan::AntiJoin {
                left,
                right,
                left_key,
                right_key,
                residual,
                ..
            } => {
                expressions.extend([left_key, right_key]);
                expressions.extend(residual);
                visit(left, relations, expressions);
                visit(right, relations, expressions);
            }
            LogicalPlan::Intersect { left, right, .. }
            | LogicalPlan::Except { left, right, .. } => {
                visit(left, relations, expressions);
                visit(right, relations, expressions);
            }
        }
    }
    fn check(expr: &Expr, relations: &[String]) -> Result<()> {
        match expr {
            Expr::Column(name) => {
                if let Some((qualifier, _)) = name.rsplit_once('.')
                    && !relations.iter().any(|r| r.eq_ignore_ascii_case(qualifier))
                {
                    return Err(sql_err(format!(
                        "correlated subqueries are unsupported: {name}"
                    )));
                }
            }
            Expr::BinaryOp { left, right, .. } | Expr::And(left, right) | Expr::Or(left, right) => {
                check(left, relations)?;
                check(right, relations)?;
            }
            Expr::IsNull(e)
            | Expr::IsNotNull(e)
            | Expr::Not(e)
            | Expr::Alias { expr: e, .. }
            | Expr::Cast { expr: e, .. }
            | Expr::Extract { expr: e, .. } => check(e, relations)?,
            Expr::Function { args, .. } => {
                for e in args {
                    check(e, relations)?;
                }
            }
            Expr::WindowFunction {
                args,
                partition_by,
                order_by,
                ..
            } => {
                for e in args
                    .iter()
                    .chain(partition_by)
                    .chain(order_by.iter().map(|(e, _, _)| e))
                {
                    check(e, relations)?;
                }
            }
            Expr::Case {
                operand,
                when_then,
                else_expr,
            } => {
                for e in operand.iter().chain(else_expr) {
                    check(e, relations)?;
                }
                for (a, b) in when_then {
                    check(a, relations)?;
                    check(b, relations)?;
                }
            }
            Expr::Like { expr, pattern, .. } => {
                check(expr, relations)?;
                check(pattern, relations)?;
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                check(expr, relations)?;
                check(low, relations)?;
                check(high, relations)?;
            }
            Expr::InList { expr, list, .. } => {
                check(expr, relations)?;
                for e in list {
                    check(e, relations)?;
                }
            }
            Expr::Literal(_) | Expr::Star => {}
        }
        Ok(())
    }
    let mut relations = Vec::new();
    let mut expressions = Vec::new();
    visit(plan, &mut relations, &mut expressions);
    for expr in expressions {
        check(expr, &relations)?;
    }
    Ok(())
}

fn sql_err(msg: impl Into<String>) -> KaveonError {
    KaveonError::Sql(msg.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_trino_approx_most_frequent_with_literal_parameters() {
        let plan = trino_logical_plan(
            "SELECT APPROX_MOST_FREQUENT(2, v, 4) FROM (VALUES (1), (1), (2)) t(v)",
            &[],
            &HashMap::new(),
            false,
        )
        .expect("APPROX_MOST_FREQUENT should lower to a configured aggregate");
        let LogicalPlan::Project { input, .. } = plan else {
            panic!("expected projection over aggregate");
        };
        let LogicalPlan::Aggregate { aggregates, .. } = *input else {
            panic!("APPROX_MOST_FREQUENT must remain an aggregate");
        };
        assert!(matches!(
            aggregates.as_slice(),
            [AggregateExpr::ApproxMostFrequent {
                expr,
                config: ApproxMostFrequentConfig {
                    buckets: 2,
                    capacity: 4
                }
            }] if matches!(expr, Expr::Column(name) if name == "v")
        ));
    }

    #[test]
    fn lowers_approx_most_frequent_filter_into_its_value_expression() {
        let plan = trino_logical_plan(
            "SELECT approx_most_frequent(2, v, 4) FILTER (WHERE v > 1) FROM input",
            &[],
            &HashMap::new(),
            false,
        )
        .unwrap();
        let LogicalPlan::Project { input, columns } = plan else {
            panic!("expected projection over aggregate");
        };
        let LogicalPlan::Aggregate {
            input, aggregates, ..
        } = *input
        else {
            panic!("expected aggregate plan");
        };
        let output_name = aggregates[0].output_name();
        assert!(matches!(columns.as_slice(), [Expr::Column(name)] if name == &output_name));
        let LogicalPlan::Project { columns, .. } = *input else {
            panic!("expected filtered aggregate input projection");
        };
        assert!(matches!(
            columns.as_slice(),
            [Expr::Alias { expr, .. }] if matches!(expr.as_ref(), Expr::Case { .. })
        ));
    }

    #[test]
    fn is_json_scalar_rejects_known_numeric_literal_overload_during_analysis() {
        let error = sql_to_logical_plan("SELECT IS_JSON_SCALAR(42)").unwrap_err();
        assert!(matches!(error, KaveonError::FunctionNotFound(ref message)
            if message == "IS_JSON_SCALAR(BIGINT)"));

        let error = trino_logical_plan("SELECT IS_JSON_SCALAR(42)", &[], &HashMap::new(), false)
            .unwrap_err();
        assert!(matches!(error, KaveonError::FunctionNotFound(ref message)
            if message == "IS_JSON_SCALAR(INTEGER)"));
    }

    #[test]
    fn union_defaults_to_distinct_and_set_quantifiers_are_preserved() {
        assert!(matches!(
            sql_to_logical_plan("SELECT x FROM a UNION SELECT x FROM b").unwrap(),
            LogicalPlan::Distinct { .. }
        ));
        assert!(matches!(
            sql_to_logical_plan("SELECT x FROM a INTERSECT ALL SELECT x FROM b").unwrap(),
            LogicalPlan::Intersect { all: true, .. }
        ));
        assert!(matches!(
            sql_to_logical_plan("SELECT x FROM a EXCEPT ALL SELECT x FROM b").unwrap(),
            LogicalPlan::Except { all: true, .. }
        ));
    }

    #[test]
    fn non_recursive_cte_self_reference_fails_closed() {
        let error = sql_to_logical_plan("WITH rows AS (SELECT * FROM rows) SELECT * FROM rows")
            .expect_err("a non-recursive CTE must not recurse during planning");
        assert!(
            error
                .to_string()
                .contains("recursive reference to non-recursive CTE 'rows'"),
            "{error}"
        );
    }

    #[test]
    fn nested_cte_shadowing_does_not_trigger_outer_recursion_guard() {
        let plan = sql_to_logical_plan(
            "WITH rows AS (WITH rows AS (VALUES (1)) SELECT * FROM rows) SELECT * FROM rows",
        )
        .expect("an inner CTE may shadow an outer CTE without being recursive");
        assert!(!format!("{plan:?}").is_empty());
    }

    #[test]
    fn joined_ctes_preserve_implicit_qualifiers() {
        let query = "WITH a(k) AS (VALUES 1,1,2,3), b(k,v) AS (VALUES (1,5),(1,7),(2,NULL)) SELECT a.k, count(b.k), sum(b.v) FROM a LEFT JOIN b ON a.k=b.k GROUP BY a.k ORDER BY a.k";
        let plan = sql_to_logical_plan(query).unwrap();
        let mut current = &plan;
        while let [input] = current.inputs().as_slice() {
            current = *input;
        }
        let LogicalPlan::Join { left, right, .. } = current else {
            panic!("expected join")
        };
        assert_eq!(join_relation_qualifier(left).as_deref(), Some("a"));
        assert_eq!(join_relation_qualifier(right).as_deref(), Some("b"));
    }

    #[test]
    fn derived_join_using_preserves_relation_qualifiers() {
        let plan = sql_to_logical_plan(
            "SELECT u.user_id FROM (SELECT user_id FROM events) u JOIN (SELECT user_id FROM users) p USING (user_id)",
        )
        .unwrap();
        let LogicalPlan::Project { input, .. } = plan else {
            panic!("expected top-level projection")
        };
        let LogicalPlan::Join {
            condition: Some(Expr::BinaryOp { left, right, .. }),
            ..
        } = *input
        else {
            panic!("expected qualified USING join")
        };
        assert_eq!(*left, Expr::Column("u.user_id".into()));
        assert_eq!(*right, Expr::Column("p.user_id".into()));
    }

    #[test]
    fn order_by_a_repeated_select_item_orders_by_its_output() {
        let plan =
            sql_to_logical_plan("SELECT k, COUNT(*) FROM t GROUP BY k ORDER BY COUNT(*) DESC")
                .unwrap();
        let LogicalPlan::Sort { input, order_by } = plan else {
            panic!("sort");
        };
        assert_eq!(order_by, vec![(Expr::Column("expr_1".into()), false, true)]);
        let LogicalPlan::Project { columns, .. } = *input else {
            panic!("projection");
        };
        assert!(matches!(&columns[1], Expr::Alias { name, .. } if name == "expr_1"));
        // An aliased item keeps its alias; a column key is untouched.
        let plan =
            sql_to_logical_plan("SELECT k, SUM(v) AS total FROM t GROUP BY k ORDER BY SUM(v), k")
                .unwrap();
        let LogicalPlan::Sort { order_by, .. } = plan else {
            panic!("sort");
        };
        assert_eq!(
            order_by,
            vec![
                (Expr::Column("total".into()), true, false),
                (Expr::Column("k".into()), true, false)
            ]
        );
    }

    #[test]
    fn order_by_select_ordinal_resolves_to_the_projected_output() {
        let plan = sql_to_logical_plan("SELECT k, COUNT(*) AS n FROM t GROUP BY k ORDER BY 2 DESC")
            .unwrap();
        let LogicalPlan::Sort { order_by, .. } = plan else {
            panic!("sort");
        };
        assert_eq!(order_by, vec![(Expr::Column("n".into()), false, true)]);
    }

    #[test]
    fn order_by_rejects_invalid_select_ordinals() {
        for (sql, message) in [
            ("SELECT k FROM t ORDER BY 0", "greater than zero"),
            ("SELECT k FROM t ORDER BY 2", "not in the select list"),
        ] {
            let error = sql_to_logical_plan(sql).unwrap_err();
            assert!(error.to_string().contains(message), "{sql}: {error}");
        }
    }

    #[test]
    fn order_by_preserves_explicit_null_placement_and_trino_defaults() {
        let LogicalPlan::Sort { order_by, .. } =
            sql_to_logical_plan("SELECT x FROM t ORDER BY x NULLS FIRST").unwrap()
        else {
            panic!("sort");
        };
        assert_eq!(order_by, vec![(Expr::Column("x".into()), true, true)]);

        let LogicalPlan::Sort { order_by, .. } =
            sql_to_logical_plan("SELECT x FROM t ORDER BY x DESC NULLS LAST").unwrap()
        else {
            panic!("sort");
        };
        assert_eq!(order_by, vec![(Expr::Column("x".into()), false, false)]);

        let LogicalPlan::Sort { order_by, .. } =
            sql_to_logical_plan("SELECT x FROM t ORDER BY x").unwrap()
        else {
            panic!("sort");
        };
        assert_eq!(order_by, vec![(Expr::Column("x".into()), true, false)]);
    }

    #[test]
    fn order_by_a_lowered_group_expression_resolves_to_its_column() {
        let plan = sql_to_logical_plan(
            "SELECT t - t % 60 AS m, COUNT(*) AS n FROM h GROUP BY t - t % 60 ORDER BY t - t % 60 LIMIT 10",
        )
        .unwrap();
        // The lowered expression is selected as `m`: the sort orders by
        // that output column and nothing rides along.
        let LogicalPlan::Limit { input, .. } = plan else {
            panic!("limit");
        };
        let LogicalPlan::Sort { order_by, input } = *input else {
            panic!("sort");
        };
        assert_eq!(order_by, vec![(Expr::Column("m".into()), true, false)]);
        assert!(matches!(*input, LogicalPlan::Project { .. }));
    }

    #[test]
    fn the_select_list_refuses_its_own_alias_and_says_why() {
        let error =
            sql_to_logical_plan("SELECT actions * 2 AS doubled, doubled + 1 AS plus_one FROM t")
                .expect_err("a SELECT item referring to an earlier alias must be refused");
        let message = error.to_string();
        assert!(
            message.contains("its own alias 'doubled'"),
            "the refusal must name the alias, got: {message}"
        );
        assert!(
            message.contains("subquery"),
            "the refusal must name a rewrite that works, got: {message}"
        );
    }

    #[test]
    fn a_later_select_item_may_reuse_a_name_that_is_not_an_alias() {
        // Only a name this list has bound is refused. Selecting the same
        // column twice, or aliasing to a name used later as a qualified
        // column, both stay legal.
        for sql in [
            "SELECT actions AS a, actions * 2 AS b FROM t",
            "SELECT t.doubled AS doubled, t.doubled * 2 AS twice FROM t",
            "SELECT actions AS doubled FROM t",
        ] {
            assert!(
                sql_to_logical_plan(sql).is_ok(),
                "this must keep planning: {sql}"
            );
        }
    }

    #[test]
    fn where_refuses_a_select_alias_and_says_why() {
        // Previously this planned, then failed in storage as "projection
        // references unknown column 'doubled'" -- telling someone their
        // Parquet file lacks a column they never asked for, when what is
        // unsupported is referring to the alias beside it.
        let error = sql_to_logical_plan("SELECT actions * 2 AS doubled FROM t WHERE doubled > 10")
            .expect_err("a WHERE referring to a SELECT alias must be refused");
        let message = error.to_string();
        assert!(
            message.contains("SELECT alias 'doubled'"),
            "the refusal must name the alias, got: {message}"
        );
        assert!(
            message.contains("before"),
            "the refusal must say why a filter cannot see it, got: {message}"
        );
        assert!(
            message.contains("Repeat the expression"),
            "the refusal must name a rewrite that works, got: {message}"
        );
    }

    #[test]
    fn where_finds_a_select_alias_however_it_is_nested() {
        // A reference inside a function, a CASE, a BETWEEN or an IN list is
        // the same unsupported reference; missing any of them puts the query
        // back on the path that fails in storage.
        for sql in [
            "SELECT actions * 2 AS doubled FROM t WHERE ABS(doubled) > 10",
            "SELECT actions * 2 AS doubled FROM t WHERE CASE WHEN doubled > 1 THEN 1 ELSE 0 END = 1",
            "SELECT actions * 2 AS doubled FROM t WHERE doubled BETWEEN 1 AND 10",
            "SELECT actions * 2 AS doubled FROM t WHERE doubled IN (1, 2, 3)",
            "SELECT actions * 2 AS doubled FROM t WHERE NOT (doubled > 10)",
            "SELECT actions * 2 AS doubled FROM t WHERE country = 'Japan' AND doubled > 10",
            "SELECT CAST(actions AS BIGINT) AS big FROM t WHERE CAST(big AS BIGINT) > 1",
        ] {
            assert!(
                sql_to_logical_plan(sql).is_err(),
                "a SELECT alias reference must be refused wherever it appears: {sql}"
            );
        }
    }

    #[test]
    fn where_still_accepts_everything_that_is_not_an_alias_reference() {
        // The refusal must not grow into rejecting legitimate queries. A
        // qualified name is a column of a relation and never an alias, which
        // matters most when a table has a column named like someone's alias.
        for sql in [
            // The alias exists but WHERE filters a real column.
            "SELECT actions * 2 AS doubled FROM t WHERE country = 'Japan'",
            // A qualified column that shares the alias's name is still that
            // column, not the alias.
            "SELECT t.doubled * 2 AS doubled FROM t WHERE t.doubled > 10",
            // No alias at all.
            "SELECT actions * 2 FROM t WHERE actions > 10",
            // An alias on a different name than the one filtered.
            "SELECT actions AS a, country AS c FROM t WHERE region = 'North'",
            // ORDER BY may refer to a select alias; only WHERE may not.
            "SELECT actions * 2 AS doubled FROM t ORDER BY doubled",
        ] {
            assert!(
                sql_to_logical_plan(sql).is_ok(),
                "this must keep planning: {sql}"
            );
        }
    }

    #[test]
    fn order_by_a_qualified_column_selected_under_an_alias_uses_the_alias() {
        // `u.country AS user_country` is what `ORDER BY u.country` means;
        // `t.country` does not stand in for it just because both are
        // "country".
        let plan = sql_to_logical_plan(
            "SELECT t.country, u.country AS user_country, COUNT(*) AS n FROM t JOIN u ON u.id = t.id GROUP BY t.country, u.country ORDER BY n DESC, t.country, u.country LIMIT 3",
        )
        .unwrap();
        let LogicalPlan::Limit { input, .. } = plan else {
            panic!("limit");
        };
        let LogicalPlan::Sort { order_by, .. } = *input else {
            panic!("sort");
        };
        assert_eq!(
            order_by,
            vec![
                (Expr::Column("n".into()), false, true),
                (Expr::Column("t.country".into()), true, false),
                (Expr::Column("user_country".into()), true, false),
            ]
        );
        // An unselected qualified column still rides along, even when a
        // column of the same bare name is selected.
        let plan = sql_to_logical_plan(
            "SELECT t.country, COUNT(*) AS n FROM t JOIN u ON u.id = t.id GROUP BY t.country, u.country ORDER BY u.country LIMIT 3",
        )
        .unwrap();
        let LogicalPlan::Project { input, columns } = plan else {
            panic!("visible projection above the ride-along");
        };
        assert_eq!(
            columns,
            vec![Expr::Column("t.country".into()), Expr::Column("n".into())]
        );
        let LogicalPlan::Limit { input, .. } = *input else {
            panic!("limit");
        };
        let LogicalPlan::Sort { order_by, .. } = *input else {
            panic!("sort");
        };
        assert_eq!(
            order_by,
            vec![(Expr::Column("u.country".into()), true, false)]
        );
    }

    #[test]
    fn order_by_an_unselected_column_rides_through_and_is_dropped() {
        let plan = sql_to_logical_plan(
            "SELECT phrase FROM t WHERE phrase <> '' ORDER BY event_time, phrase LIMIT 10",
        )
        .unwrap();
        let LogicalPlan::Project { input, columns } = plan else {
            panic!("visible projection on top");
        };
        assert_eq!(columns, vec![Expr::Column("phrase".into())]);
        let LogicalPlan::Limit { input, count: 10 } = *input else {
            panic!("limit under the visible projection");
        };
        let LogicalPlan::Sort { input, order_by } = *input else {
            panic!("sort");
        };
        assert_eq!(
            order_by,
            vec![
                (Expr::Column("event_time".into()), true, false),
                (Expr::Column("phrase".into()), true, false)
            ]
        );
        let LogicalPlan::Project { columns, .. } = *input else {
            panic!("extended projection");
        };
        assert_eq!(
            columns,
            vec![
                Expr::Column("phrase".into()),
                Expr::Column("event_time".into())
            ]
        );
        // A selected key changes nothing.
        let plan = sql_to_logical_plan("SELECT a, b FROM t ORDER BY b").unwrap();
        assert!(matches!(plan, LogicalPlan::Sort { .. }));
    }

    #[test]
    fn date_literals_are_day_numbers() {
        assert_eq!(parse_date_days("1970-01-01"), Some(0));
        assert_eq!(parse_date_days("2013-07-01"), Some(15887));
        assert_eq!(parse_date_days("1969-12-31"), Some(-1));
        assert_eq!(parse_date_days("2013-13-01"), None);
        let plan = sql_to_logical_plan("SELECT x FROM t WHERE d >= DATE '2013-07-01'").unwrap();
        let LogicalPlan::Project { input, .. } = plan else {
            panic!("projection");
        };
        let LogicalPlan::Filter { predicate, .. } = *input else {
            panic!("filter");
        };
        assert_eq!(
            predicate,
            Expr::BinaryOp {
                left: Box::new(Expr::Column("d".into())),
                op: BinaryOp::Ge,
                right: Box::new(Expr::Literal(ScalarValue::Int64(15887))),
            }
        );
    }

    #[test]
    fn projected_date_literals_keep_date_type() {
        let plan = sql_to_logical_plan("SELECT DATE '2013-07-01' AS d").unwrap();
        let LogicalPlan::Project { columns, .. } = plan else {
            panic!("projection");
        };
        assert!(matches!(
            &columns[0],
            Expr::Alias { expr, name }
                if name == "d"
                    && matches!(expr.as_ref(), Expr::Cast { data_type: CastTarget::Date32, .. })
        ));
    }

    #[test]
    fn decimal_typed_literals_lower_to_exact_decimal_values() {
        let plan = sql_to_logical_plan("SELECT DECIMAL '1.20' AS amount").unwrap();
        let LogicalPlan::Project { columns, .. } = plan else {
            panic!("projection");
        };
        assert!(matches!(
            &columns[0],
            Expr::Alias { expr, name }
                if name == "amount"
                    && matches!(expr.as_ref(), Expr::Literal(ScalarValue::Decimal128 { value: 120, scale: 2, .. }))
        ));
    }

    #[test]
    fn time_typed_literals_lower_to_runtime_time_values() {
        let plan = sql_to_logical_plan("SELECT TIME '12:34:56.789' AS t").unwrap();
        let LogicalPlan::Project { columns, .. } = plan else {
            panic!("projection");
        };
        assert!(matches!(
            &columns[0],
            Expr::Alias { expr, name }
                if name == "t"
                    && matches!(expr.as_ref(), Expr::Function { name, .. } if name == "TIME_LITERAL")
        ));
    }

    #[test]
    fn protocol_time_requires_numeric_offsets_and_keeps_native_z() {
        let sql = "SELECT TIME '01:02:03.123456789Z' AS p9";
        assert!(sql_to_logical_plan(sql).is_ok());
        assert!(matches!(
            trino_logical_plan(sql, &[], &Default::default(), false),
            Err(KaveonError::InvalidLiteral(_))
        ));
        for bad in ["12:34:00+14:01", "25:00:00-03:00", "11:22:33 UTC"] {
            assert!(matches!(
                trino_logical_plan(
                    &format!("SELECT TIME '{bad}' AS t"),
                    &[],
                    &Default::default(),
                    false
                ),
                Err(KaveonError::InvalidLiteral(_))
            ));
        }
        let mut short = "1:2-03:30".to_string();
        normalize_protocol_time(&mut short).unwrap();
        assert_eq!(short, "01:02:00-03:30");
    }

    #[test]
    fn time_with_time_zone_literal_keeps_its_distinct_runtime_expression() {
        let plan = sql_to_logical_plan("SELECT TIME '12:34:56.789 +05:30' AS t").unwrap();
        let LogicalPlan::Project { columns, .. } = plan else {
            panic!("projection");
        };
        assert!(matches!(
            &columns[0],
            Expr::Alias { expr, name }
                if name == "t"
                    && matches!(expr.as_ref(), Expr::Function { name, .. } if name == "TIME_WITH_TIME_ZONE_LITERAL")
        ));
    }

    #[test]
    fn year_month_and_day_second_interval_literals_keep_typed_runtime_expressions() {
        let plan = sql_to_logical_plan(
            "SELECT INTERVAL '2-3' YEAR TO MONTH AS months, INTERVAL '3 04:05:06.789' DAY TO SECOND AS duration",
        )
        .unwrap();
        let LogicalPlan::Project { columns, .. } = plan else {
            panic!("projection");
        };
        assert!(matches!(
            &columns[0],
            Expr::Alias { expr, name }
                if name == "months"
                    && matches!(expr.as_ref(), Expr::Function { name, .. } if name == "INTERVAL_YEAR_TO_MONTH_LITERAL")
        ));
        assert!(matches!(
            &columns[1],
            Expr::Alias { expr, name }
                if name == "duration"
                    && matches!(expr.as_ref(), Expr::Function { name, .. } if name == "INTERVAL_DAY_TO_SECOND_LITERAL")
        ));
    }

    #[test]
    fn unsupported_interval_ranges_and_precision_fail_during_analysis() {
        let LogicalPlan::Project { columns, .. } =
            sql_to_logical_plan("SELECT INTERVAL '1' YEAR").unwrap()
        else {
            panic!("expected project")
        };
        assert_eq!(
            columns[0],
            Expr::Function {
                name: "INTERVAL_MONTHS".into(),
                args: vec![Expr::Literal(ScalarValue::Int64(12))]
            }
        );
        for sql in [
            "SELECT INTERVAL '1' YEAR TO DAY",
            "SELECT INTERVAL '--1.25' SECOND",
            "SELECT INTERVAL '1 02:03:04.1234567' DAY TO SECOND(7)",
        ] {
            assert!(sql_to_logical_plan(sql).is_err(), "{sql}");
        }
    }

    #[test]
    fn timestamp_literals_lower_to_typed_timestamp_casts() {
        let plan = sql_to_logical_plan(
            "SELECT TIMESTAMP '2026-10-13 12:34:56.789' AS ts, TIMESTAMP '2026-10-13 12:34:56Z' AS utc_ts FROM t",
        )
        .unwrap();
        let LogicalPlan::Project { columns, .. } = plan else {
            panic!("projection");
        };
        assert_eq!(
            columns[0],
            Expr::Alias {
                expr: Box::new(Expr::Cast {
                    expr: Box::new(Expr::Literal(ScalarValue::Utf8(
                        "2026-10-13 12:34:56.789".into(),
                    ))),
                    data_type: CastTarget::TimestampMicros {
                        with_timezone: false,
                    },
                }),
                name: "ts".into(),
            }
        );
        assert!(matches!(
            &columns[1],
            Expr::Alias {
                expr,
                name
            } if name == "utc_ts"
                && matches!(expr.as_ref(), Expr::Cast {
                    data_type: CastTarget::TimestampMicros { with_timezone: true },
                    ..
                })
        ));
    }

    #[test]
    fn timestamp_literals_resolve_and_retain_their_own_zone() {
        for (suffix, zone) in [
            (" America/Los_Angeles", "America/Los_Angeles"),
            (" Etc/GMT+5", "Etc/GMT+5"),
            (" +05:30", "+05:30"),
            ("-08:00", "-08:00"),
            (" UTC", "UTC"),
        ] {
            let local = "2024-02-29 23:45:12.123";
            let sql = format!("SELECT TIMESTAMP '{local}{suffix}'");
            let LogicalPlan::Project { columns, .. } = sql_to_logical_plan(&sql).unwrap() else {
                panic!("expected projection");
            };
            assert_eq!(
                columns[0],
                Expr::Function {
                    name: format!("AT_TIME_ZONE_SESSION__{zone}__TARGET__{zone}"),
                    args: vec![Expr::Cast {
                        expr: Box::new(Expr::Literal(ScalarValue::Utf8(local.into()))),
                        data_type: CastTarget::TimestampMicros {
                            with_timezone: false,
                        },
                    }],
                }
            );
        }
    }

    #[test]
    fn interval_arithmetic_on_dates_lowers_to_day_numbers() {
        // A day interval keeps day-number arithmetic for DATE literals and
        // uses a runtime unit-aware function for typed columns.
        let filter = |sql: &str| {
            let plan = sql_to_logical_plan(sql).unwrap();
            let LogicalPlan::Project { input, .. } = plan else {
                panic!("projection");
            };
            let LogicalPlan::Filter { predicate, .. } = *input else {
                panic!("filter");
            };
            predicate
        };
        let day = |days: i64| Box::new(Expr::Literal(ScalarValue::Int64(days)));
        assert_eq!(
            filter("SELECT x FROM t WHERE d <= DATE '1998-12-01' - INTERVAL '90' DAY"),
            Expr::BinaryOp {
                left: Box::new(Expr::Column("d".into())),
                op: BinaryOp::Le,
                right: Box::new(Expr::BinaryOp {
                    left: day(parse_date_days("1998-12-01").unwrap()),
                    op: BinaryOp::Plus,
                    right: day(-90),
                }),
            }
        );
        assert_eq!(
            filter("SELECT x FROM t WHERE d + INTERVAL '7' DAY < e"),
            Expr::BinaryOp {
                left: Box::new(Expr::Function {
                    name: "INTERVAL_ADD_DAYS".into(),
                    args: vec![
                        Expr::Column("d".into()),
                        Expr::Literal(ScalarValue::Int64(7))
                    ],
                }),
                op: BinaryOp::Lt,
                right: Box::new(Expr::Column("e".into())),
            }
        );
        // Month and year intervals shift the calendar of a DATE literal.
        let shifted = |sql: &str, expected: &str| {
            assert_eq!(
                filter(sql),
                Expr::BinaryOp {
                    left: Box::new(Expr::Column("d".into())),
                    op: BinaryOp::Lt,
                    right: day(parse_date_days(expected).unwrap()),
                },
                "{sql}"
            );
        };
        shifted(
            "SELECT x FROM t WHERE d < DATE '1993-07-01' + INTERVAL '3' MONTH",
            "1993-10-01",
        );
        shifted(
            "SELECT x FROM t WHERE d < DATE '1994-01-01' + INTERVAL '1' YEAR",
            "1995-01-01",
        );
        shifted(
            "SELECT x FROM t WHERE d < DATE '1995-11-15' + INTERVAL '3' MONTH",
            "1996-02-15",
        );
        shifted(
            "SELECT x FROM t WHERE d < DATE '1998-01-31' + INTERVAL '1' MONTH",
            "1998-02-28",
        );
        shifted(
            "SELECT x FROM t WHERE d < DATE '1996-01-31' + INTERVAL '1' MONTH",
            "1996-02-29",
        );
        shifted(
            "SELECT x FROM t WHERE d < DATE '1996-03-31' - INTERVAL '1' MONTH",
            "1996-02-29",
        );
        shifted(
            "SELECT x FROM t WHERE d < DATE '2000-02-29' - INTERVAL '1' YEAR",
            "1999-02-28",
        );
        shifted(
            "SELECT x FROM t WHERE d < DATE '1993-01-01' - INTERVAL '13' MONTH",
            "1991-12-01",
        );
        shifted(
            "SELECT x FROM t WHERE d < DATE '1995-01-31' + INTERVAL '1' QUARTER",
            "1995-04-30",
        );
        // A calendar shift of a typed column remains a runtime operation.
        assert_eq!(
            filter("SELECT x FROM t WHERE d + INTERVAL '1' MONTH < e"),
            Expr::BinaryOp {
                left: Box::new(Expr::Function {
                    name: "DATE_ADD_MONTHS".into(),
                    args: vec![
                        Expr::Column("d".into()),
                        Expr::Literal(ScalarValue::Int64(1))
                    ],
                }),
                op: BinaryOp::Lt,
                right: Box::new(Expr::Column("e".into())),
            }
        );
        assert_eq!(
            filter("SELECT x FROM t WHERE ts + INTERVAL '2' HOUR < e"),
            Expr::BinaryOp {
                left: Box::new(Expr::Function {
                    name: "INTERVAL_ADD_SECONDS".into(),
                    args: vec![
                        Expr::Column("ts".into()),
                        Expr::Literal(ScalarValue::Int64(7_200))
                    ],
                }),
                op: BinaryOp::Lt,
                right: Box::new(Expr::Column("e".into())),
            }
        );
        assert_eq!(
            filter("SELECT x FROM t WHERE d + INTERVAL '2' WEEK < e"),
            Expr::BinaryOp {
                left: Box::new(Expr::Function {
                    name: "INTERVAL_ADD_DAYS".into(),
                    args: vec![
                        Expr::Column("d".into()),
                        Expr::Literal(ScalarValue::Int64(14))
                    ],
                }),
                op: BinaryOp::Lt,
                right: Box::new(Expr::Column("e".into())),
            }
        );
        // The binder supplies the source type; logical planning preserves the
        // operation and the executor rejects a DATE column explicitly.
        assert!(sql_to_logical_plan("SELECT x FROM t WHERE d + INTERVAL '1' HOUR < e").is_ok());
        let error = sql_to_logical_plan(
            "SELECT x FROM t WHERE d < DATE '2000-01-01' + INTERVAL '9223372036854775807' YEAR",
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("calendar offset overflows"), "{error}");
        assert!(sql_to_logical_plan("SELECT INTERVAL '1' DAY FROM t").is_ok());
        assert!(sql_to_logical_plan("SELECT INTERVAL '9223372036854775807' DAY FROM t").is_err());
        assert!(
            sql_to_logical_plan("SELECT x FROM t WHERE d < DATE '1993-07-01' + INTERVAL '1' HOUR")
                .is_err()
        );
    }

    #[test]
    fn date_add_lowers_trino_units_to_typed_operators() {
        let plan = sql_to_logical_plan(
            "SELECT DATE_ADD('week', 2, DATE '2026-01-01'), DATE_ADD('quarter', 1, DATE '2026-01-01'), DATE_ADD('hour', 3, TIMESTAMP '2026-01-01 00:00:00') FROM t",
        )
        .unwrap();
        let debug = format!("{plan:?}");
        assert!(debug.contains("DATE_ADD_SECONDS"));
        assert!(debug.contains("Literal(Int64(20468))"), "{debug}");
        assert!(debug.contains("Literal(Int64(20544))"), "{debug}");
        let millis = sql_to_logical_plan(
            "SELECT DATE_ADD('millisecond', 1, CAST('2026-01-01 00:00:00' AS TIMESTAMP)) FROM t",
        )
        .unwrap();
        assert!(format!("{millis:?}").contains("DATE_ADD_MILLISECONDS"));
        let micros = sql_to_logical_plan(
            "SELECT DATEADD(microsecond, 250, CAST('2026-01-01 00:00:00' AS TIMESTAMP)) FROM t",
        )
        .unwrap();
        assert!(format!("{micros:?}").contains("DATE_ADD_MICROSECONDS"));
        let time = sql_to_logical_plan(
            "SELECT DATEADD(hour, 1, CAST('23:00:00' AS TIME)), DATEADD(millisecond, 1, CAST('23:59:59.999999' AS TIME)) FROM t",
        )
        .unwrap();
        let time = format!("{time:?}");
        assert!(time.contains("DATE_ADD_SECONDS"), "{time}");
        assert!(time.contains("DATE_ADD_MILLISECONDS"), "{time}");
    }

    #[test]
    fn date_sub_lowers_to_negative_typed_offsets() {
        let plan = sql_to_logical_plan(
            "SELECT DATE_SUB('week', 2, DATE '2026-01-15'), DATE_SUB('month', 1, DATE '2026-03-31'), DATE_SUB('hour', 3, TIMESTAMP '2026-01-01 00:00:00') FROM t",
        )
        .unwrap();
        let debug = format!("{plan:?}");
        assert!(debug.contains("DATE_ADD_SECONDS"), "{debug}");
        assert!(debug.contains("Literal(Int64(20454))"), "{debug}");
        assert!(debug.contains("Literal(Int64(20512))"), "{debug}");
        assert!(debug.contains("Literal(Int64(-10800))"), "{debug}");
        let error = sql_to_logical_plan(
            "SELECT DATE_SUB('week', 1327620987836253668, DATE '2026-01-01') FROM t",
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("DATE_SUB amount overflows INT64"), "{error}");
    }

    #[test]
    fn civil_dates_round_trip_through_day_numbers() {
        for date in [
            "1970-01-01",
            "1969-12-31",
            "1992-01-01",
            "1996-02-29",
            "1998-12-31",
            "2000-02-29",
            "2026-09-16",
            "1900-03-01",
            "2100-02-28",
        ] {
            let days = parse_date_days(date).unwrap();
            let (year, month, day) = civil_from_days(days);
            assert_eq!(format!("{year:04}-{month:02}-{day:02}"), date);
        }
    }

    #[test]
    fn group_by_without_aggregates_is_distinct_over_the_keys() {
        let plan =
            sql_to_logical_plan("SELECT country FROM u WHERE locale = 1 GROUP BY country").unwrap();
        let LogicalPlan::Project { input, .. } = plan else {
            panic!("outer projection");
        };
        let LogicalPlan::Distinct { input } = *input else {
            panic!("distinct over the keys");
        };
        let LogicalPlan::Project { input, columns } = *input else {
            panic!("key projection");
        };
        assert_eq!(columns, vec![Expr::Column("country".into())]);
        assert!(matches!(*input, LogicalPlan::Filter { .. }));
        // An expression key still aggregates.
        assert!(matches!(
            sql_to_logical_plan("SELECT UPPER(country) FROM u GROUP BY UPPER(country)").unwrap(),
            LogicalPlan::Project { input, .. } if matches!(*input, LogicalPlan::Aggregate { .. })
        ));
    }

    #[test]
    fn grouping_modifiers_lower_to_explicit_grouping_sets() {
        for (sql, marker) in [
            (
                "SELECT country, COUNT(*) FROM u GROUP BY country WITH ROLLUP",
                "Union",
            ),
            (
                "SELECT country, COUNT(*) FROM u GROUP BY country WITH CUBE",
                "Union",
            ),
        ] {
            let plan = sql_to_logical_plan(sql).unwrap();
            assert!(
                format!("{plan:?}").contains(marker),
                "{sql} did not lower: {plan:?}"
            );
        }
    }

    #[test]
    fn unsupported_grouping_modifiers_fail_closed() {
        for sql in [
            "SELECT country, COUNT(*) FROM u GROUP BY country WITH TOTALS",
            "SELECT country, COUNT(*) FROM u GROUP BY ROLLUP(country), region WITH CUBE",
        ] {
            assert!(sql_to_logical_plan(sql).is_err(), "{sql} must fail closed");
        }
    }

    #[test]
    fn fabric_group_by_all_groups_simple_projected_columns() {
        let plan = sql_to_logical_plan("SELECT country AS area, COUNT(*) AS n FROM u GROUP BY ALL")
            .expect("GROUP BY ALL should infer the projected column key");
        let rendered = format!("{plan:?}");
        assert!(
            rendered.contains("group_by: [Column(\"country\")]"),
            "{rendered}"
        );
        assert!(rendered.contains("Count"), "{rendered}");
    }

    #[test]
    fn fabric_group_by_all_rejects_ambiguous_and_unsupported_shapes() {
        for sql in [
            "SELECT *, COUNT(*) FROM u GROUP BY ALL",
            "SELECT country AS x, region AS X, COUNT(*) FROM u GROUP BY ALL",
            "SELECT LOWER(country), COUNT(*) FROM u GROUP BY ALL",
            "SELECT country, COUNT(*) FROM u GROUP BY ALL WITH ROLLUP",
        ] {
            let error = sql_to_logical_plan(sql)
                .expect_err("unsupported GROUP BY ALL shape must fail explicitly");
            assert!(error.to_string().contains("GROUP BY ALL"), "{error}");
        }
    }

    #[test]
    fn lowers_group_and_aggregate_expressions_below_aggregation() {
        let plan = sql_to_logical_plan("SELECT CAST(CAST(x AS DECIMAL(20,4)) AS VARCHAR) AS k, SUM(CAST(x AS DECIMAL(20,4))) FROM t GROUP BY CAST(x AS DECIMAL(20,4))").unwrap();
        let LogicalPlan::Project { input, columns } = plan else {
            panic!("project");
        };
        let LogicalPlan::Aggregate {
            input,
            group_by,
            aggregates,
        } = *input
        else {
            panic!("aggregate");
        };
        assert!(matches!(&*input, LogicalPlan::Project { .. }));
        assert!(matches!(&group_by[0], Expr::Column(name) if name == "__kaveon_group_0"));
        assert!(
            matches!(&aggregates[0], AggregateExpr::Sum { expr: Expr::Column(name), .. } if name == "__kaveon_arg_0")
        );
        assert!(matches!(&columns[1], Expr::Column(name) if name == "sum___kaveon_arg_0"));
    }

    #[test]
    fn constant_group_key_is_projected_without_hashing() {
        let plan = sql_to_logical_plan(
            "SELECT 1, URL, COUNT(*) AS c FROM hits GROUP BY 1, URL ORDER BY c DESC LIMIT 10",
        )
        .unwrap();
        let LogicalPlan::Limit { input, .. } = plan else {
            panic!("limit");
        };
        let LogicalPlan::Sort { input, .. } = *input else {
            panic!("sort");
        };
        let LogicalPlan::Project { input, .. } = *input else {
            panic!("projection");
        };
        let LogicalPlan::Aggregate { group_by, .. } = *input else {
            panic!("aggregate");
        };
        assert_eq!(group_by, vec![Expr::Column("URL".into())]);
    }

    #[test]
    fn aggregate_discovery_descends_through_scalar_arguments() {
        let plan = sql_to_logical_plan("SELECT NULLIF(SUM(qty), 0) AS divisor FROM t").unwrap();
        assert_eq!(plan.aggregates().len(), 1);
        let plan =
            sql_to_logical_plan("SELECT SUM(price * qty) / NULLIF(SUM(qty), 0) AS weighted FROM t")
                .unwrap();
        assert_eq!(plan.aggregates().len(), 2);
        assert!(sql_to_logical_plan("SELECT SUM(ABS(MAX(qty))) FROM t").is_err());
    }

    #[test]
    fn an_expression_over_a_simple_aggregate_is_lowered_to_its_column() {
        let plan = sql_to_logical_plan("SELECT 0.2 * avg(x) AS a, max(y) FROM t").unwrap();
        let LogicalPlan::Project { input, columns } = plan else {
            panic!("project");
        };
        assert_eq!(
            columns[0],
            Expr::Alias {
                expr: Box::new(Expr::BinaryOp {
                    left: Box::new(Expr::Literal(ScalarValue::Decimal128 {
                        value: 2,
                        precision: 2,
                        scale: 1
                    })),
                    op: BinaryOp::Multiply,
                    right: Box::new(Expr::Column("avg___kaveon_arg_0".into())),
                }),
                name: "a".into()
            }
        );
        assert_eq!(columns[1], Expr::Column("max___kaveon_arg_1".into()));
        let LogicalPlan::Aggregate { aggregates, .. } = *input else {
            panic!("aggregate");
        };
        assert!(
            matches!(&aggregates[0], AggregateExpr::Avg { expr: Expr::Column(name), .. } if name == "__kaveon_arg_0")
        );
        // Plain and aliased aggregates keep their direct form and names.
        let plan = sql_to_logical_plan("SELECT sum(x), avg(y) AS a FROM t").unwrap();
        let LogicalPlan::Project { columns, .. } = plan else {
            panic!("project");
        };
        assert!(matches!(&columns[0], Expr::Function { name, .. } if name == "SUM"));
    }

    #[test]
    fn parses_simple_select() {
        let plan = sql_to_logical_plan("SELECT * FROM users").unwrap();
        match plan {
            LogicalPlan::Scan { table, .. } => assert_eq!(table, "users"),
            _ => panic!("expected Scan for SELECT *"),
        }
    }

    #[test]
    fn parses_constant_array_unnest_in_from() {
        let plan = sql_to_logical_plan("SELECT * FROM UNNEST(ARRAY[1, 2]) AS t(value)").unwrap();
        assert!(matches!(
            plan,
            LogicalPlan::Unnest {
                columns,
                with_ordinality: false,
                ..
            } if columns == vec!["value"]
        ));
    }

    #[test]
    fn parses_sequence_array_unnest_in_from() {
        let plan = sql_to_logical_plan("SELECT * FROM UNNEST(SEQUENCE(1, 3)) AS t(value)").unwrap();
        assert!(matches!(
            plan,
            LogicalPlan::Unnest { columns, .. } if columns == vec!["value"]
        ));
    }

    #[test]
    fn parses_array_function_unnest_in_from() {
        let plan = sql_to_logical_plan(
            "SELECT * FROM UNNEST(ARRAY_CONCAT(ARRAY[1], ARRAY[2, 3])) AS t(value)",
        )
        .unwrap();
        assert!(matches!(
            plan,
            LogicalPlan::Unnest { columns, .. } if columns == vec!["value"]
        ));
    }

    #[test]
    fn parses_array_append_prepend_and_remove_unnest_in_from() {
        for function in ["ARRAY_APPEND", "ARRAY_PREPEND", "ARRAY_REMOVE"] {
            let sql = format!("SELECT * FROM UNNEST({function}(ARRAY[1, 2], 3)) AS t(value)");
            let plan = sql_to_logical_plan(&sql).unwrap();
            assert!(
                matches!(plan, LogicalPlan::Unnest { ref columns, .. } if columns == &["value".to_owned()]),
                "{sql}: {plan:?}"
            );
        }
    }

    #[test]
    fn parses_map_array_function_unnest_in_from() {
        let plan = sql_to_logical_plan(
            "SELECT * FROM UNNEST(MAP_KEYS(MAP(ARRAY['a'], ARRAY[1]))) AS t(value)",
        )
        .unwrap();
        assert!(matches!(
            plan,
            LogicalPlan::Unnest { columns, .. } if columns == vec!["value"]
        ));
    }

    #[test]
    fn parses_map_entries_array_unnest_in_from() {
        let plan = sql_to_logical_plan(
            "SELECT * FROM UNNEST(MAP_ENTRIES(MAP(ARRAY['a'], ARRAY[1]))) AS t(key, value)",
        )
        .unwrap();
        assert!(matches!(
            plan,
            LogicalPlan::Unnest { columns, .. } if columns == vec!["key", "value"]
        ));
    }

    #[test]
    fn parses_direct_map_unnest_in_from() {
        let plan = sql_to_logical_plan(
            "SELECT * FROM UNNEST(MAP(ARRAY['a', 'b'], ARRAY[1, 2])) AS t(key, value)",
        )
        .unwrap();
        let LogicalPlan::Unnest {
            expressions,
            columns,
            ..
        } = plan
        else {
            panic!("expected direct MAP UNNEST plan");
        };
        assert_eq!(columns, vec!["key", "value"]);
        assert!(matches!(
            &expressions[0],
            Expr::Function { name, args }
                if name == "MAP_ENTRIES" && args.len() == 1
        ));
    }

    #[test]
    fn parses_correlated_map_array_unnest_with_ordinality() {
        let plan = sql_to_logical_plan(
            "SELECT x.id, entries.key, entries.value, entries.extra, entries.ord FROM (VALUES (1), (2)) AS x(id) CROSS JOIN LATERAL UNNEST(MAP(ARRAY['id'], ARRAY[x.id]), ARRAY[x.id, x.id + 10]) WITH ORDINALITY AS entries(key, value, extra, ord) ORDER BY x.id, entries.ord",
        )
        .unwrap();
        let rendered = format!("{plan:?}");
        assert!(rendered.contains("columns: [\"key\", \"value\", \"extra\"]"));
        assert!(rendered.contains("ordinality_column: \"ord\""));
    }

    #[test]
    fn parses_row_array_unnest_in_from() {
        let plan = sql_to_logical_plan(
            "SELECT * FROM UNNEST(ARRAY[ROW(1, 'a'), ROW(2, 'b')]) AS t(id, label)",
        )
        .unwrap();
        assert!(matches!(
            plan,
            LogicalPlan::Unnest { columns, .. } if columns == vec!["id", "label"]
        ));
    }

    #[test]
    fn parses_lateral_function_unnest_in_from() {
        let plan = sql_to_logical_plan(
            "SELECT * FROM (VALUES (1)) AS x(id) CROSS JOIN LATERAL UNNEST(ARRAY[10, 20]) AS u(value)",
        )
        .unwrap();
        let rendered = format!("{plan:?}");
        assert!(
            rendered.contains("Unnest"),
            "expected lateral UNNEST plan: {rendered}"
        );
        assert!(
            rendered.contains("value"),
            "expected alias in lateral UNNEST plan: {rendered}"
        );
    }

    #[test]
    fn binds_correlated_lateral_unnest_against_the_left_scope() {
        let plan = sql_to_logical_plan(
            "SELECT x.id, u.value FROM (VALUES (1)) AS x(id) CROSS JOIN LATERAL UNNEST(ARRAY[x.id, 2]) AS u(value)",
        )
        .expect("a lateral array may reference the left relation");
        let rendered = format!("{plan:?}");
        assert!(
            rendered.contains("join_type: Cross"),
            "expected lateral cross join: {rendered}"
        );
        assert!(
            rendered.contains("x.id"),
            "expected bound outer column: {rendered}"
        );
    }

    #[test]
    fn binds_correlated_lateral_unnest_with_ordinality() {
        let plan = sql_to_logical_plan(
            "SELECT x.id, u.value, u.ord FROM (VALUES (1)) AS x(id) CROSS JOIN LATERAL UNNEST(ARRAY[x.id, 2]) WITH ORDINALITY AS u(value, ord)",
        )
        .expect("a lateral array may carry ordinality");
        let rendered = format!("{plan:?}");
        assert!(rendered.contains("with_ordinality: true"), "{rendered}");
        assert!(
            rendered.contains("ordinality_column: \"ord\""),
            "{rendered}"
        );
    }

    #[test]
    fn parses_trino_correlated_unnest_without_lateral_keyword() {
        let plan = sql_to_logical_plan(
            "SELECT source_id, item, ordinality FROM (VALUES (1, ARRAY[10, 20]), (2, ARRAY[30])) AS source(source_id, items) CROSS JOIN UNNEST(items) WITH ORDINALITY AS expanded(item, ordinality) ORDER BY source_id, ordinality",
        )
        .expect("Trino treats UNNEST in a join as implicitly lateral");
        let rendered = format!("{plan:?}");
        assert!(rendered.contains("with_ordinality: true"), "{rendered}");
        assert!(
            rendered.contains("ordinality_column: \"ordinality\""),
            "{rendered}"
        );
        assert!(rendered.contains("items"), "{rendered}");
    }

    #[test]
    fn binds_correlated_lateral_unnest_with_offset_alias_order() {
        let plan = sql_to_logical_plan(
            "SELECT x.id, u.value, u.pos FROM (VALUES (1)) AS x(id) CROSS JOIN LATERAL UNNEST(ARRAY[x.id, 2]) AS u(value) WITH OFFSET AS pos",
        )
        .expect("the dialect offset form should parse");
        let rendered = format!("{plan:?}");
        assert!(rendered.contains("ordinality_start: 0"), "{rendered}");
    }

    #[test]
    fn parses_multiple_constant_array_unnest_in_from() {
        let plan = sql_to_logical_plan(
            "SELECT * FROM UNNEST(ARRAY[1, 2], ARRAY[3]) AS t(left_col, right_col)",
        )
        .unwrap();
        assert!(matches!(
            plan,
            LogicalPlan::Unnest {
                expressions,
                columns,
                with_ordinality: false,
                ..
            } if expressions.len() == 2 && columns == vec!["left_col", "right_col"]
        ));
    }

    #[test]
    fn parses_constant_array_unnest_with_ordinality() {
        let plan = sql_to_logical_plan(
            "SELECT * FROM UNNEST(ARRAY['a', 'b']) WITH ORDINALITY AS t(value, n)",
        )
        .unwrap();
        assert!(matches!(
            plan,
            LogicalPlan::Unnest {
                columns,
                with_ordinality: true,
                ordinality_column,
                ..
            } if columns == vec!["value"] && ordinality_column == "n"
        ));
    }

    #[test]
    fn parses_constant_array_unnest_with_zero_based_offset() {
        let plan =
            sql_to_logical_plan("SELECT * FROM UNNEST(ARRAY['a', 'b']) WITH OFFSET AS n").unwrap();
        assert!(matches!(
            plan,
            LogicalPlan::Unnest {
                columns,
                with_ordinality: true,
                ordinality_column,
                ordinality_start: 0,
                ..
            } if columns == vec!["unnest"] && ordinality_column == "n"
        ));
    }

    #[test]
    fn parses_select_with_columns() {
        let plan = sql_to_logical_plan("SELECT name, age FROM users").unwrap();
        match plan {
            LogicalPlan::Project { columns, .. } => assert_eq!(columns.len(), 2),
            _ => panic!("expected Project"),
        }
    }

    #[test]
    fn parses_where_clause() {
        let plan = sql_to_logical_plan("SELECT * FROM users WHERE age > 21").unwrap();
        match plan {
            LogicalPlan::Filter { predicate, .. } => match predicate {
                Expr::BinaryOp { op, .. } => assert_eq!(op, BinaryOp::Gt),
                _ => panic!("expected BinaryOp"),
            },
            _ => panic!("expected Filter"),
        }
    }

    #[test]
    fn parses_aggregate() {
        let plan = sql_to_logical_plan("SELECT city, COUNT(*) FROM users GROUP BY city").unwrap();
        match plan {
            LogicalPlan::Project { input, .. } => match *input {
                LogicalPlan::Aggregate {
                    group_by,
                    aggregates,
                    ..
                } => {
                    assert_eq!(group_by.len(), 1);
                    assert_eq!(aggregates.len(), 1);
                }
                _ => panic!("expected Aggregate under Project"),
            },
            _ => panic!("expected Project"),
        }
    }

    #[test]
    fn parses_order_by() {
        let plan = sql_to_logical_plan("SELECT * FROM users ORDER BY name ASC, age DESC").unwrap();
        match plan {
            LogicalPlan::Sort { order_by, .. } => {
                assert_eq!(order_by.len(), 2);
                assert!(order_by[0].1);
                assert!(!order_by[1].1);
            }
            _ => panic!("expected Sort"),
        }
    }

    #[test]
    fn parses_limit() {
        let plan = sql_to_logical_plan("SELECT * FROM users LIMIT 10").unwrap();
        match plan {
            LogicalPlan::Limit { count, .. } => assert_eq!(count, 10),
            _ => panic!("expected Limit"),
        }
    }

    #[test]
    fn parses_complex_query() {
        let plan = sql_to_logical_plan(
            "SELECT city, SUM(amount) FROM orders WHERE status = 'completed' GROUP BY city ORDER BY city LIMIT 5",
        )
        .unwrap();
        match plan {
            LogicalPlan::Limit { count: 5, input } => match *input {
                LogicalPlan::Sort { input, .. } => match *input {
                    LogicalPlan::Project { input, .. } => match *input {
                        LogicalPlan::Aggregate { input, .. } => match *input {
                            LogicalPlan::Filter { input, .. } => match *input {
                                LogicalPlan::Scan { table, .. } => {
                                    assert_eq!(table, "orders");
                                }
                                _ => panic!("expected Scan"),
                            },
                            _ => panic!("expected Filter"),
                        },
                        _ => panic!("expected Aggregate"),
                    },
                    _ => panic!("expected Project"),
                },
                _ => panic!("expected Sort"),
            },
            _ => panic!("expected Limit"),
        }
    }

    #[test]
    fn rejects_empty_query() {
        assert!(sql_to_logical_plan("").is_err());
    }

    #[test]
    fn rejects_insert() {
        assert!(sql_to_logical_plan("INSERT INTO users VALUES (1)").is_err());
    }

    #[test]
    fn preserves_count_distinct_semantics() {
        // A lone COUNT(DISTINCT x) counts the distinct x rows instead.
        let plan = sql_to_logical_plan("SELECT COUNT(DISTINCT user_id) FROM events").unwrap();
        let LogicalPlan::Project { input, .. } = plan else {
            panic!("expected project")
        };
        let LogicalPlan::Aggregate {
            aggregates, input, ..
        } = *input
        else {
            panic!("expected aggregate")
        };
        assert!(matches!(
            aggregates.as_slice(),
            [AggregateExpr::Count { distinct: false, expr: Expr::Column(column) }] if column == "user_id"
        ));
        let LogicalPlan::Distinct { input } = *input else {
            panic!("distinct rows feed the count");
        };
        assert!(matches!(*input, LogicalPlan::Project { ref columns, .. }
            if columns == &[Expr::Column("user_id".into())]));
        // Mixed with another aggregate, the exact distinct state remains.
        let plan =
            sql_to_logical_plan("SELECT k, COUNT(DISTINCT user_id), SUM(v) FROM events GROUP BY k")
                .unwrap();
        let LogicalPlan::Project { input, .. } = plan else {
            panic!("expected project")
        };
        let LogicalPlan::Aggregate { aggregates, .. } = *input else {
            panic!("expected aggregate")
        };
        assert!(matches!(
            aggregates.as_slice(),
            [
                AggregateExpr::Count { distinct: true, .. },
                AggregateExpr::Sum { .. }
            ]
        ));
    }

    #[test]
    fn plans_supported_join_types() {
        for (keyword, expected) in [
            ("INNER JOIN", JoinType::Inner),
            ("LEFT JOIN", JoinType::Left),
            ("RIGHT JOIN", JoinType::Right),
            ("FULL JOIN", JoinType::Full),
        ] {
            let sql = format!("SELECT * FROM users u {keyword} orders o ON u.id = o.user_id");
            let LogicalPlan::Join {
                join_type,
                condition,
                ..
            } = sql_to_logical_plan(&sql).unwrap()
            else {
                panic!("expected join")
            };
            assert_eq!(join_type, expected);
            assert!(condition.is_some());
        }
        let LogicalPlan::Join {
            join_type,
            condition,
            ..
        } = sql_to_logical_plan("SELECT * FROM users CROSS JOIN regions").unwrap()
        else {
            panic!("expected cross join")
        };
        assert_eq!(join_type, JoinType::Cross);
        assert!(condition.is_none());
    }

    #[test]
    fn lowers_join_using_to_qualified_equality_keys() {
        let plan =
            sql_to_logical_plan("SELECT u.id, o.amount FROM users u JOIN orders o USING (id)")
                .unwrap();
        let LogicalPlan::Project { input, .. } = plan else {
            panic!("unexpected plan: {plan:?}")
        };
        let LogicalPlan::Join {
            join_type: JoinType::Inner,
            condition: Some(Expr::BinaryOp { left, op, right }),
            ..
        } = *input
        else {
            panic!("JOIN USING should lower to an inner equality join")
        };
        assert_eq!(op, BinaryOp::Eq);
        assert_eq!(*left, Expr::Column("u.id".into()));
        assert_eq!(*right, Expr::Column("o.id".into()));
    }

    #[test]
    fn lowers_using_over_a_composite_left_relation() {
        let plan =
            sql_to_logical_plan("SELECT * FROM (SELECT id FROM users) u JOIN orders o USING (id)")
                .unwrap();
        let LogicalPlan::Project { input, .. } = plan else {
            panic!("expected top-level projection")
        };
        let LogicalPlan::Join {
            condition: Some(Expr::BinaryOp { left, right, .. }),
            ..
        } = *input
        else {
            panic!("expected qualified USING join")
        };
        assert_eq!(*left, Expr::Column("u.id".into()));
        assert_eq!(*right, Expr::Column("o.id".into()));
    }

    #[test]
    fn lowers_using_over_a_wildcard_derived_scan() {
        let plan = sql_to_logical_plan(
            "SELECT u.id, o.amount FROM (SELECT * FROM users) u JOIN orders o USING (id)",
        )
        .unwrap();
        let LogicalPlan::Project { input, .. } = plan else {
            panic!("expected top-level projection")
        };
        let LogicalPlan::Join {
            condition: Some(Expr::BinaryOp { left, right, .. }),
            ..
        } = *input
        else {
            panic!("expected qualified USING join")
        };
        assert_eq!(*left, Expr::Column("u.id".into()));
        assert_eq!(*right, Expr::Column("o.id".into()));
    }

    #[test]
    fn lowers_using_over_a_nested_derived_relation() {
        let plan = sql_to_logical_plan(
            "SELECT u.id, o.amount FROM (SELECT id FROM (SELECT id FROM users) inner_u) u JOIN orders o USING (id)",
        )
        .unwrap();
        let LogicalPlan::Project { input, .. } = plan else {
            panic!("expected top-level projection")
        };
        let LogicalPlan::Join {
            condition: Some(Expr::BinaryOp { left, right, .. }),
            ..
        } = *input
        else {
            panic!("expected qualified USING join")
        };
        assert_eq!(*left, Expr::Column("u.id".into()));
        assert_eq!(*right, Expr::Column("o.id".into()));
    }

    #[test]
    fn lowers_using_over_an_uncorrelated_lateral_relation() {
        let plan = sql_to_logical_plan(
            "SELECT u.id, o.amount FROM users u JOIN LATERAL (SELECT id FROM orders) o USING (id)",
        )
        .unwrap();
        let LogicalPlan::Project { input, .. } = plan else {
            panic!("expected top-level projection")
        };
        let LogicalPlan::Join {
            condition: Some(Expr::BinaryOp { left, right, .. }),
            ..
        } = *input
        else {
            panic!("expected qualified USING join")
        };
        assert_eq!(*left, Expr::Column("u.id".into()));
        assert_eq!(*right, Expr::Column("o.id".into()));
    }

    #[test]
    fn lowers_using_over_a_derived_relation_with_column_aliases() {
        let plan = sql_to_logical_plan(
            "SELECT u.uid, o.uid FROM (SELECT user_id FROM users) u(uid) JOIN (SELECT user_id FROM events) o(uid) USING (uid)",
        )
        .unwrap();
        let LogicalPlan::Project { input, .. } = plan else {
            panic!("expected top-level projection")
        };
        let LogicalPlan::Join {
            condition: Some(Expr::BinaryOp { left, right, .. }),
            ..
        } = *input
        else {
            panic!("expected qualified USING join")
        };
        assert_eq!(*left, Expr::Column("u.uid".into()));
        assert_eq!(*right, Expr::Column("o.uid".into()));
    }

    #[test]
    fn correlated_lateral_using_preserves_lateral_predicate_for_binding() {
        let plan = sql_to_logical_plan(
            "SELECT u.user_id, o.actions FROM users u JOIN LATERAL (SELECT user_id, actions FROM events WHERE events.user_id = u.user_id) o USING (user_id)",
        )
        .unwrap();
        assert!(format!("{plan:?}").contains("u.user_id"));
    }

    #[test]
    fn lowers_inner_residual_join_to_cross_join_and_filter() {
        let plan = sql_to_logical_plan(
            "SELECT * FROM users u JOIN orders o ON u.id = o.user_id AND u.value > o.value",
        )
        .unwrap();
        let LogicalPlan::Filter { input, predicate } = plan else {
            panic!("an inner residual join should be filtered after its cross join");
        };
        assert!(matches!(predicate, Expr::And(_, _)));
        let LogicalPlan::Join {
            join_type: JoinType::Cross,
            condition: None,
            ..
        } = *input
        else {
            panic!("residual inner join should lower to a cross join");
        };
    }

    #[test]
    fn parses_case_when() {
        let plan = sql_to_logical_plan("SELECT CASE WHEN x > 1 THEN 'big' ELSE 'small' END FROM t")
            .unwrap();
        assert!(matches!(plan, LogicalPlan::Project { .. }));
    }

    #[test]
    fn parses_like() {
        let plan = sql_to_logical_plan("SELECT * FROM t WHERE name LIKE '%foo%'").unwrap();
        match plan {
            LogicalPlan::Filter { predicate, .. } => {
                assert!(matches!(predicate, Expr::Like { negated: false, .. }));
            }
            _ => panic!("expected Filter"),
        }
    }

    #[test]
    fn parses_not_like() {
        let plan = sql_to_logical_plan("SELECT * FROM t WHERE name NOT LIKE 'a%'").unwrap();
        match plan {
            LogicalPlan::Filter { predicate, .. } => {
                assert!(matches!(predicate, Expr::Like { negated: true, .. }));
            }
            _ => panic!("expected Filter"),
        }
    }

    #[test]
    fn parses_between() {
        let plan = sql_to_logical_plan("SELECT * FROM t WHERE x BETWEEN 1 AND 10").unwrap();
        match plan {
            LogicalPlan::Filter { predicate, .. } => {
                assert!(matches!(predicate, Expr::Between { negated: false, .. }));
            }
            _ => panic!("expected Filter"),
        }
    }

    #[test]
    fn parses_in_list() {
        let plan = sql_to_logical_plan("SELECT * FROM t WHERE x IN (1, 2, 3)").unwrap();
        match plan {
            LogicalPlan::Filter { predicate, .. } => {
                assert!(matches!(
                    predicate,
                    Expr::InList {
                        negated: false,
                        ref list,
                        ..
                    } if list.len() == 3
                ));
            }
            _ => panic!("expected Filter"),
        }
    }

    #[test]
    fn parses_cast() {
        let plan = sql_to_logical_plan("SELECT CAST(x AS BIGINT) FROM t").unwrap();
        match plan {
            LogicalPlan::Project { columns, .. } => {
                assert!(matches!(
                    columns[0],
                    Expr::Cast {
                        data_type: CastTarget::Int64,
                        ..
                    }
                ));
            }
            _ => panic!("expected Project"),
        }
    }

    #[test]
    fn parses_cast_to_date() {
        let plan = sql_to_logical_plan("SELECT CAST(event_date AS DATE) FROM events").unwrap();
        let LogicalPlan::Project { columns, .. } = plan else {
            panic!("expected Project");
        };
        assert!(matches!(
            columns[0],
            Expr::Cast {
                data_type: CastTarget::Date32,
                ..
            }
        ));
    }

    #[test]
    fn parses_real_as_single_precision() {
        let plan = sql_to_logical_plan("SELECT CAST(event_value AS REAL) FROM events").unwrap();
        let LogicalPlan::Project { columns, .. } = plan else {
            panic!("expected Project");
        };
        assert!(matches!(
            columns[0],
            Expr::Cast {
                data_type: CastTarget::Float32,
                ..
            }
        ));
    }

    #[test]
    fn parses_decimal_map_cast_members_with_precision_and_scale() {
        let plan = sql_to_logical_plan(
            "SELECT CAST(NULL AS MAP(DECIMAL(10, 2), NUMERIC(8, 3))) FROM events",
        )
        .unwrap();
        let LogicalPlan::Project { columns, .. } = plan else {
            panic!("expected Project");
        };
        let Expr::Cast { data_type, .. } = &columns[0] else {
            panic!("expected Cast");
        };
        assert_eq!(
            data_type,
            &CastTarget::Map {
                key: Box::new(CastTarget::Decimal128 {
                    precision: 10,
                    scale: 2,
                }),
                value: Box::new(CastTarget::Decimal128 {
                    precision: 8,
                    scale: 3,
                }),
            }
        );
    }

    #[test]
    fn decimal_map_cast_members_reject_invalid_precision_and_scale() {
        for member in [
            "DECIMAL(0, 0)",
            "DECIMAL(39, 2)",
            "DECIMAL(10, 11)",
            "NUMERIC(256, 2)",
        ] {
            for target in [
                format!("MAP({member}, BIGINT)"),
                format!("MAP(VARCHAR, {member})"),
            ] {
                let error =
                    sql_to_logical_plan(&format!("SELECT CAST(NULL AS {target}) FROM events"))
                        .unwrap_err()
                        .to_string();
                assert!(error.contains("DECIMAL"), "{target}: {error}");
            }
        }
    }

    #[test]
    fn parses_map_cast_with_scalar_array_values() {
        for (member, target) in [
            ("ARRAY(BIGINT)", CastTarget::Int64),
            ("ARRAY<BIGINT>", CastTarget::Int64),
            (
                "ARRAY(DECIMAL(10, 2))",
                CastTarget::Decimal128 {
                    precision: 10,
                    scale: 2,
                },
            ),
        ] {
            let plan = sql_to_logical_plan(&format!(
                "SELECT CAST(NULL AS MAP(VARCHAR, {member})) FROM events"
            ))
            .unwrap();
            let LogicalPlan::Project { columns, .. } = plan else {
                panic!("expected Project");
            };
            let Expr::Cast { data_type, .. } = &columns[0] else {
                panic!("expected Cast");
            };
            assert_eq!(
                data_type,
                &CastTarget::Map {
                    key: Box::new(CastTarget::Utf8),
                    value: Box::new(CastTarget::Array(Box::new(target))),
                }
            );
        }
    }

    #[test]
    fn bounded_map_cast_fallback_rejects_unsupported_complex_members() {
        for target in [
            "MAP(ARRAY(BIGINT), ARRAY(BIGINT))",
            "MAP(VARCHAR, ARRAY(ARRAY(ARRAY(BIGINT))))",
            "MAP(VARCHAR, ARRAY(MAP(VARCHAR, BIGINT)))",
            "MAP(VARCHAR, ARRAY(ROW(x BIGINT)))",
            "MAP(VARCHAR, MAP(DECIMAL(10, 2), BIGINT))",
        ] {
            assert!(
                sql_to_logical_plan(&format!("SELECT CAST(NULL AS {target}) FROM events")).is_err(),
                "{target}"
            );
        }
    }

    #[test]
    fn parses_bounded_nested_array_map_values() {
        let plan = sql_to_logical_plan(
            "SELECT CAST(NULL AS MAP(VARCHAR, ARRAY(ARRAY(BIGINT)))) FROM events",
        )
        .unwrap();
        let LogicalPlan::Project { columns, .. } = plan else {
            panic!("expected Project");
        };
        let Expr::Cast { data_type, .. } = &columns[0] else {
            panic!("expected Cast");
        };
        assert_eq!(
            data_type,
            &CastTarget::Map {
                key: Box::new(CastTarget::Utf8),
                value: Box::new(CastTarget::Array(Box::new(CastTarget::Array(Box::new(
                    CastTarget::Int64
                ),)))),
            }
        );
    }

    #[test]
    fn map_cast_scalar_array_values_validate_decimal_bounds() {
        for member in ["DECIMAL(0, 0)", "DECIMAL(39, 2)", "DECIMAL(10, 11)"] {
            let error = sql_to_logical_plan(&format!(
                "SELECT CAST(NULL AS MAP(VARCHAR, ARRAY({member}))) FROM events"
            ))
            .unwrap_err()
            .to_string();
            assert!(error.contains("DECIMAL"), "{member}: {error}");
        }
    }

    #[test]
    fn parses_cast_to_timestamp_with_timezone() {
        let plan =
            sql_to_logical_plan("SELECT CAST(event_time AS TIMESTAMP WITH TIME ZONE) FROM events")
                .unwrap();
        let LogicalPlan::Project { columns, .. } = plan else {
            panic!("expected Project");
        };
        assert!(matches!(
            columns[0],
            Expr::Cast {
                data_type: CastTarget::TimestampMicros {
                    with_timezone: true
                },
                ..
            }
        ));
    }

    #[test]
    fn lowers_at_time_zone_for_fixed_offsets_and_iana_zone_ids() {
        let plan = sql_to_logical_plan(
            "SELECT CAST(event_time AS TIMESTAMP) AT TIME ZONE '+05:30' FROM events",
        )
        .expect("fixed-offset AT TIME ZONE should lower");
        let rendered = format!("{plan:?}");
        assert!(rendered.contains("AT_TIME_ZONE"), "{rendered}");
        assert!(rendered.contains("+05:30"), "{rendered}");
        let named = sql_to_logical_plan(
            "SELECT CAST(event_time AS TIMESTAMP) AT TIME ZONE 'America/Los_Angeles' FROM events",
        )
        .expect("literal IANA regions are supported");
        let rendered = format!("{named:?}");
        assert!(
            rendered.contains("AT_TIME_ZONE_America/Los_Angeles"),
            "{rendered}"
        );
        let error = sql_to_logical_plan(
            "SELECT CAST(event_time AS TIMESTAMP) AT TIME ZONE zone FROM events",
        )
        .expect_err("the zone must be a literal for deterministic result metadata")
        .to_string();
        assert!(error.contains("literal"), "{error}");
    }

    #[test]
    fn lowers_with_timezone_with_a_literal_iana_zone() {
        let plan = sql_to_logical_plan(
            "SELECT with_timezone(CAST(event_time AS TIMESTAMP), 'America/Los_Angeles') FROM events",
        )
        .expect("literal-zone with_timezone is supported");
        let rendered = format!("{plan:?}");
        assert!(
            rendered.contains("WITH_TIMEZONE_America/Los_Angeles"),
            "{rendered}"
        );
        let error = sql_to_logical_plan(
            "SELECT with_timezone(CAST(event_time AS TIMESTAMP), zone) FROM events",
        )
        .expect_err("dynamic zone expressions do not provide stable result metadata")
        .to_string();
        assert!(error.contains("literal zone"), "{error}");
    }

    #[test]
    fn epoch_functions_preserve_session_and_explicit_zones() {
        let sql = "SELECT current_timezone(), from_unixtime(t), from_unixtime_nanos(t), \
                   from_unixtime(t, 'Asia/Kolkata'), from_unixtime(t, -3, -30), \
                   from_unixtime(t, 0, 45) FROM events";
        let LogicalPlan::Project { columns, .. } = trino_logical_plan_with_session_timezone(
            sql,
            &[],
            &HashMap::new(),
            false,
            "America/Los_Angeles",
        )
        .unwrap() else {
            panic!("expected projection");
        };
        let names = [
            "__KAVEON_CURRENT_ZONE_America/Los_Angeles",
            "__KAVEON_EPOCH_MS_America/Los_Angeles",
            "__KAVEON_EPOCH_NS_America/Los_Angeles",
            "__KAVEON_EPOCH_MS_Asia/Kolkata",
            "__KAVEON_EPOCH_MS_-03:30",
            "__KAVEON_EPOCH_MS_+00:45",
        ];
        assert_eq!(columns.len(), names.len());
        for (i, name) in names.iter().enumerate() {
            let args = if i == 0 {
                vec![]
            } else {
                vec![Expr::Column("t".into())]
            };
            assert_eq!(
                columns[i],
                Expr::Function {
                    name: (*name).into(),
                    args
                }
            );
        }
        let LogicalPlan::Project { columns, .. } =
            sql_to_logical_plan("SELECT from_unixtime(t) FROM events").unwrap()
        else {
            panic!("expected native projection");
        };
        assert!(matches!(&columns[0], Expr::Function { name, .. } if name == "FROM_UNIXTIME"));
    }

    #[test]
    fn epoch_functions_require_static_zones_and_valid_arity() {
        for call in [
            "current_timezone(1)",
            "from_unixtime_nanos(1, 'UTC')",
            "from_unixtime(0, zone)",
            "from_unixtime(0, 14, 1)",
            "from_unixtime(0, 1, minutes)",
        ] {
            let sql = format!("SELECT {call} FROM events");
            assert!(
                trino_logical_plan(&sql, &[], &HashMap::new(), false).is_err(),
                "{call}"
            );
        }
    }

    #[test]
    fn trino_at_time_zone_embeds_request_session_timezone() {
        let sql = "SELECT TIMESTAMP '2024-03-10 01:30:00' AT TIME ZONE 'America/Los_Angeles' AS before_dst, TIMESTAMP '2024-03-10 03:30:00' AT TIME ZONE 'America/Los_Angeles' AS after_dst";
        for (session_timezone, marker) in [
            (
                "UTC",
                "AT_TIME_ZONE_SESSION__UTC__TARGET__America/Los_Angeles",
            ),
            (
                "America/Los_Angeles",
                "AT_TIME_ZONE_SESSION__America/Los_Angeles__TARGET__America/Los_Angeles",
            ),
        ] {
            let plan = trino_logical_plan_with_session_timezone(
                sql,
                &[],
                &HashMap::new(),
                false,
                session_timezone,
            )
            .expect("Trino request timezone is included in AT TIME ZONE planning");
            let rendered = format!("{plan:?}");
            assert!(rendered.contains(marker), "{rendered}");
        }
    }

    #[test]
    fn parses_having() {
        let plan =
            sql_to_logical_plan("SELECT city, COUNT(*) FROM t GROUP BY city HAVING COUNT(*) > 5")
                .unwrap();
        match plan {
            LogicalPlan::Project { input, .. } => match *input {
                LogicalPlan::Filter { input, .. } => {
                    assert!(matches!(*input, LogicalPlan::Aggregate { .. }));
                }
                _ => panic!("expected Filter (HAVING) after Aggregate"),
            },
            _ => panic!("expected Project"),
        }
    }

    #[test]
    fn having_aggregates_are_computed_even_when_the_projection_does_not_select_them() {
        let plan = sql_to_logical_plan(
            "SELECT l_orderkey FROM lineitem GROUP BY l_orderkey HAVING sum(l_quantity) > 300",
        )
        .unwrap();
        let LogicalPlan::Project { input, columns } = plan else {
            panic!("projection");
        };
        assert_eq!(columns, vec![Expr::Column("l_orderkey".into())]);
        let LogicalPlan::Filter { input, predicate } = *input else {
            panic!("HAVING filter");
        };
        assert!(matches!(
            predicate,
            Expr::BinaryOp {
                op: BinaryOp::Gt,
                ..
            }
        ));
        let LogicalPlan::Aggregate {
            group_by,
            aggregates,
            ..
        } = *input
        else {
            panic!("an aggregate, not the DISTINCT a bare GROUP BY lowers to");
        };
        assert_eq!(group_by, vec![Expr::Column("l_orderkey".into())]);
        assert_eq!(
            aggregates,
            vec![AggregateExpr::Sum {
                expr: Expr::Column("l_quantity".into()),
                distinct: false
            }]
        );
        // An aggregate the projection already carries is computed once.
        let plan = sql_to_logical_plan(
            "SELECT k, SUM(x) AS s FROM t GROUP BY k HAVING SUM(x) > 1 AND COUNT(*) > 2",
        )
        .unwrap();
        let LogicalPlan::Project { input, .. } = plan else {
            panic!("projection");
        };
        let LogicalPlan::Filter { input, .. } = *input else {
            panic!("HAVING filter");
        };
        let LogicalPlan::Aggregate { aggregates, .. } = *input else {
            panic!("aggregate");
        };
        assert_eq!(
            aggregates,
            vec![
                AggregateExpr::Sum {
                    expr: Expr::Column("x".into()),
                    distinct: false
                },
                AggregateExpr::Count {
                    expr: Expr::Star,
                    distinct: false
                }
            ]
        );
    }

    #[test]
    fn a_scalar_subquery_in_where_is_a_single_row_join() {
        let plan =
            sql_to_logical_plan("SELECT a FROM t WHERE b > (SELECT avg(b) FROM t WHERE c = 1)")
                .unwrap();
        let LogicalPlan::Project { input, .. } = plan else {
            panic!("projection");
        };
        let LogicalPlan::Filter { input, predicate } = *input else {
            panic!("filter");
        };
        assert_eq!(
            predicate,
            Expr::BinaryOp {
                left: Box::new(Expr::Column("b".into())),
                op: BinaryOp::Gt,
                right: Box::new(Expr::Column("__kaveon_scalar_0".into())),
            }
        );
        let LogicalPlan::Join {
            left,
            right,
            join_type: JoinType::Left,
            condition: Some(Expr::Literal(ScalarValue::Bool(true))),
            ..
        } = *input
        else {
            panic!("left join preserves the outer row when the scalar is empty");
        };
        assert!(matches!(*left, LogicalPlan::Scan { .. }));
        let LogicalPlan::Project { input, columns } = *right else {
            panic!("the subquery projects its one column under the scalar's name");
        };
        assert_eq!(
            columns,
            vec![Expr::Alias {
                expr: Box::new(Expr::Function {
                    name: "AVG".into(),
                    args: vec![Expr::Column("b".into())]
                }),
                name: "__kaveon_scalar_0".into()
            }]
        );
        assert!(matches!(*input, LogicalPlan::Aggregate { .. }));
        // Two scalars take distinct names.
        let plan = sql_to_logical_plan(
            "SELECT a FROM t WHERE b > (SELECT avg(b) FROM t) AND c < (SELECT max(c) FROM u)",
        )
        .unwrap();
        let LogicalPlan::Project { input, .. } = plan else {
            panic!("projection");
        };
        let LogicalPlan::Filter { predicate, .. } = *input else {
            panic!("filter");
        };
        let Expr::And(_, second) = predicate else {
            panic!("both conjuncts");
        };
        assert!(matches!(
            *second,
            Expr::BinaryOp { right, .. } if *right == Expr::Column("__kaveon_scalar_1".into())
        ));
        // A subquery that could yield several rows is planned with a runtime
        // cardinality assertion; only a shape with multiple output columns is
        // rejected during planning.
        let sql = "SELECT a FROM t WHERE b > (SELECT max(b), min(b) FROM t)";
        assert!(sql_to_logical_plan(sql).is_err(), "{sql}");
        let plan = sql_to_logical_plan("SELECT (SELECT max(b) FROM t) AS max_b FROM t")
            .expect("single-row scalar projections are supported");
        let LogicalPlan::Project { input, columns } = plan else {
            panic!("projection");
        };
        assert_eq!(
            columns,
            vec![Expr::Alias {
                expr: Box::new(Expr::Column("__kaveon_scalar_0".into())),
                name: "max_b".into(),
            }]
        );
        let LogicalPlan::Join {
            left,
            right,
            join_type: JoinType::Left,
            condition: Some(Expr::Literal(ScalarValue::Bool(true))),
            ..
        } = *input
        else {
            panic!("projection scalar should null-extend its one-row relation");
        };
        assert!(matches!(*left, LogicalPlan::Scan { .. }));
        assert!(matches!(*right, LogicalPlan::Project { .. }));

        let plan = sql_to_logical_plan("SELECT (SELECT 42) AS answer FROM t")
            .expect("a scalar literal subquery has one implicit row");
        let LogicalPlan::Project { input, columns } = plan else {
            panic!("literal scalar projection");
        };
        assert_eq!(
            columns,
            vec![Expr::Alias {
                expr: Box::new(Expr::Column("__kaveon_scalar_0".into())),
                name: "answer".into(),
            }]
        );
        let LogicalPlan::Join {
            right,
            join_type: JoinType::Left,
            condition: Some(Expr::Literal(ScalarValue::Bool(true))),
            ..
        } = *input
        else {
            panic!("literal scalar should cross join its one-row relation");
        };
        assert!(matches!(*right, LogicalPlan::Project { .. }));
        let empty = sql_to_logical_plan("SELECT (SELECT 42 WHERE false) FROM t")
            .expect("a zero-row scalar subquery is NULL, not a planning error");
        let LogicalPlan::Project { input, .. } = empty else {
            panic!("projection");
        };
        let LogicalPlan::Join {
            right,
            join_type: JoinType::Left,
            condition: Some(Expr::Literal(ScalarValue::Bool(true))),
            ..
        } = *input
        else {
            panic!("empty scalar must preserve the outer row with a left join");
        };
        assert!(matches!(*right, LogicalPlan::Project { .. }));
    }

    #[test]
    fn scalar_subquery_accepts_multirow_capable_shapes_with_runtime_assertion() {
        let sqls = [
            "SELECT a FROM t WHERE b > (SELECT b FROM t)",
            "SELECT a FROM t WHERE b > (SELECT max(b) FROM t GROUP BY c)",
            "SELECT (SELECT b FROM t) FROM t",
            "SELECT (SELECT b FROM t LIMIT 2) FROM t",
            "SELECT (SELECT b FROM t ORDER BY b LIMIT 2) FROM t",
            "SELECT (SELECT b FROM t OFFSET 1 LIMIT 2) FROM t",
        ];
        for sql in sqls {
            let plan = sql_to_logical_plan(sql).expect(sql);
            let debug = format!("{plan:?}");
            assert!(
                debug.contains("assert_single_match: true"),
                "{sql}: {debug}"
            );
        }
        let error = sql_to_logical_plan("SELECT a FROM t WHERE b > (SELECT max(b), min(b) FROM t)")
            .expect_err("scalar subqueries still require exactly one output column");
        assert!(error.to_string().contains("must select exactly one column"));
    }

    #[test]
    fn scalar_aggregate_positive_limit_keeps_the_scalar_shape() {
        let plan = sql_to_logical_plan("SELECT (SELECT avg(b) FROM t LIMIT 1) AS answer FROM t")
            .expect("a positive limit cannot change an ungrouped aggregate's one row");
        let debug = format!("{plan:?}");
        assert!(debug.contains("__kaveon_scalar_0"), "{debug}");
        assert!(!debug.contains("Limit"), "{debug}");

        let plan = sql_to_logical_plan("SELECT (SELECT avg(b) FROM t LIMIT 2) AS answer FROM t")
            .expect("LIMIT 2 cannot make a global aggregate emit more than one row");
        let debug = format!("{plan:?}");
        assert!(debug.contains("__kaveon_scalar_0"), "{debug}");
        assert!(!debug.contains("Limit"), "{debug}");
    }

    #[test]
    fn scalar_aggregate_having_can_return_zero_rows_and_is_null_extended() {
        let plan = sql_to_logical_plan(
            "SELECT (SELECT max(b) FROM t HAVING max(b) > 100) AS answer FROM t",
        )
        .expect("HAVING can remove the aggregate row; scalar semantics require NULL");
        let LogicalPlan::Project { input, .. } = plan else {
            panic!("projection");
        };
        let LogicalPlan::Join {
            right,
            join_type: JoinType::Left,
            condition: Some(Expr::Literal(ScalarValue::Bool(true))),
            ..
        } = *input
        else {
            panic!("zero-row aggregate scalar must preserve the outer row");
        };
        let LogicalPlan::Project { input, .. } = *right else {
            panic!("scalar projection");
        };
        assert!(matches!(*input, LogicalPlan::Filter { .. }));
    }

    #[test]
    fn scalar_subqueries_inside_functions_are_lowered_before_binding() {
        let plan =
            sql_to_logical_plan("SELECT COALESCE((SELECT max(b) FROM t), 0) AS answer FROM t")
                .expect("a scalar subquery is a valid COALESCE argument");
        let debug = format!("{plan:?}");
        assert!(debug.contains("__kaveon_scalar_0"), "{debug}");
        assert!(debug.contains("COALESCE"), "{debug}");

        let plan = sql_to_logical_plan(
            "SELECT CASE WHEN (SELECT count(*) FROM t) > 0 THEN 1 ELSE 0 END AS has_rows FROM t",
        )
        .expect("a scalar subquery is a valid CASE operand");
        let debug = format!("{plan:?}");
        assert!(debug.contains("__kaveon_scalar_0"), "{debug}");
        assert!(debug.contains("Case"), "{debug}");
    }

    #[test]
    fn scalar_non_aggregate_positive_limit_is_bounded_to_one_row() {
        let plan = sql_to_logical_plan("SELECT (SELECT b FROM t LIMIT 1) AS answer FROM t")
            .expect("a positive scalar limit bounds a one-column relation");
        let debug = format!("{plan:?}");
        assert!(debug.contains("__kaveon_scalar_0"), "{debug}");
        assert!(debug.contains("Limit"), "{debug}");
    }

    #[test]
    fn scalar_non_aggregate_ordered_positive_limit_is_bounded_to_one_row() {
        let plan =
            sql_to_logical_plan("SELECT (SELECT b FROM t ORDER BY b LIMIT 1) AS answer FROM t")
                .expect("an ordered scalar limit remains bounded to one row");
        let debug = format!("{plan:?}");
        assert!(debug.contains("__kaveon_scalar_0"), "{debug}");
        assert!(debug.contains("Limit"), "{debug}");
    }

    #[test]
    fn scalar_non_aggregate_offset_then_positive_limit_is_bounded() {
        let plan =
            sql_to_logical_plan("SELECT (SELECT b FROM t OFFSET 1 LIMIT 1) AS answer FROM t")
                .expect("an offset followed by a positive scalar limit remains bounded");
        let debug = format!("{plan:?}");
        assert!(debug.contains("__kaveon_scalar_0"), "{debug}");
        assert!(debug.contains("Offset"), "{debug}");
        assert!(debug.contains("Limit"), "{debug}");
    }

    #[test]
    fn scalar_non_aggregate_ordered_offset_then_limit_is_bounded() {
        let plan = sql_to_logical_plan(
            "SELECT (SELECT b FROM t ORDER BY b OFFSET 1 LIMIT 1) AS answer FROM t",
        )
        .expect("an ordered offset followed by a scalar limit remains bounded");
        let debug = format!("{plan:?}");
        assert!(debug.contains("__kaveon_scalar_0"), "{debug}");
        assert!(debug.contains("Offset"), "{debug}");
        assert!(debug.contains("Limit"), "{debug}");
    }

    #[test]
    fn scalar_zero_limit_becomes_a_single_null_row() {
        let plan = sql_to_logical_plan("SELECT (SELECT b FROM t LIMIT 0) AS answer FROM t")
            .expect("an empty scalar subquery returns NULL");
        let debug = format!("{plan:?}");
        assert!(debug.contains("__kaveon_scalar_0"), "{debug}");
        assert!(!debug.contains("Limit"), "{debug}");
    }

    #[test]
    fn scalar_aggregate_positive_offset_becomes_a_single_null_row() {
        let plan = sql_to_logical_plan("SELECT (SELECT avg(b) FROM t OFFSET 1) AS answer FROM t")
            .expect("offsetting a one-row aggregate produces a NULL scalar");
        let debug = format!("{plan:?}");
        assert!(debug.contains("__kaveon_scalar_0"), "{debug}");
        assert!(!debug.contains("Offset"), "{debug}");
    }

    #[test]
    fn prepared_parameters_fail_with_an_explicit_binding_diagnostic() {
        let error = sql_to_logical_plan("SELECT * FROM t WHERE user_id = $1").unwrap_err();
        assert!(error.to_string().contains(
            "prepared parameter '$1' is not supported; bind values before submitting SQL"
        ));
    }

    #[test]
    fn binds_positional_parameters_as_typed_ast_literals() {
        let plan = sql_to_logical_plan_for_binder_with_parameters(
            "SELECT * FROM t WHERE user_id = $1 AND active = $2",
            &[ScalarValue::Int64(42), ScalarValue::Bool(true)],
        )
        .unwrap();
        let text = format!("{plan:?}");
        assert!(
            text.contains("Int64(42)"),
            "integer parameter was not bound"
        );
        assert!(
            text.contains("Bool(true)"),
            "boolean parameter was not bound"
        );
    }

    #[test]
    fn binds_array_parameters_as_typed_array_expressions() {
        let plan = sql_to_logical_plan_for_binder_with_parameter_values(
            "SELECT 2 IN UNNEST(?) FROM t",
            &[ParameterValue::Array(vec![
                ParameterValue::Scalar(ScalarValue::Int64(1)),
                ParameterValue::Scalar(ScalarValue::Int64(2)),
            ])],
            &HashMap::new(),
        )
        .unwrap();
        let debug = format!("{plan:?}");
        assert!(debug.contains("name: \"CONTAINS\""), "{debug}");
        assert!(debug.contains("name: \"ARRAY\""), "{debug}");
    }

    #[test]
    fn rejects_missing_or_binds_sequential_parameters_before_planning() {
        let missing = sql_to_logical_plan_for_binder_with_parameters(
            "SELECT * FROM t WHERE user_id = $2",
            &[ScalarValue::Int64(42)],
        )
        .unwrap_err();
        assert!(missing.to_string().contains("parameter $2 is not bound"));
        let named = sql_to_logical_plan_for_binder_with_parameters(
            "SELECT * FROM t WHERE user_id = ? AND region = ?",
            &[ScalarValue::Int64(42), ScalarValue::Utf8("EU".into())],
        )
        .unwrap();
        let text = format!("{named:?}");
        assert!(text.contains("Int64(42)"));
        assert!(text.contains("Utf8(\"EU\")"));
        let named = sql_to_logical_plan_for_binder_with_parameters(
            "SELECT * FROM t WHERE region = :region",
            &[ScalarValue::Utf8("EU".into())],
        )
        .unwrap_err();
        assert!(
            named
                .to_string()
                .contains("unsupported parameter placeholder ':region'")
        );
    }

    #[test]
    fn null_safe_comparisons_lower_to_recursive_null_safe_functions() {
        for (sql, expected) in [
            (
                "SELECT * FROM t WHERE a IS DISTINCT FROM b",
                "KAVEON_IS_DISTINCT_FROM",
            ),
            (
                "SELECT * FROM t WHERE a IS NOT DISTINCT FROM b",
                "KAVEON_IS_NOT_DISTINCT_FROM",
            ),
        ] {
            let plan = sql_to_logical_plan(sql).unwrap();
            let debug = format!("{plan:?}");
            assert!(
                debug.contains(expected),
                "{sql} lost its null-safe operator"
            );
        }
    }

    #[test]
    fn try_cast_lowers_to_a_safe_typed_expression() {
        let plan = sql_to_logical_plan("SELECT TRY_CAST(value AS BIGINT) FROM t").unwrap();
        let debug = format!("{plan:?}");
        assert!(debug.contains("TRY_CAST_INT64"));
    }

    #[test]
    fn try_lowers_cast_and_json_parse_to_safe_vectorized_forms() {
        let cast = sql_to_logical_plan("SELECT TRY(CAST(value AS BIGINT)) FROM t").unwrap();
        assert!(format!("{cast:?}").contains("TRY_CAST_INT64"));
        let json = sql_to_logical_plan("SELECT TRY(JSON_PARSE(payload)) FROM t").unwrap();
        assert!(format!("{json:?}").contains("TRY_JSON_PARSE"));
    }

    #[test]
    fn try_lowers_json_format_and_array_get() {
        let format = sql_to_logical_plan("SELECT TRY(JSON_FORMAT(payload)) FROM t").unwrap();
        assert!(format!("{format:?}").contains("TRY_JSON_FORMAT"));
        let array = sql_to_logical_plan("SELECT TRY(JSON_ARRAY_GET(payload, 0)) FROM t").unwrap();
        assert!(format!("{array:?}").contains("TRY_JSON_ARRAY_GET"));
    }

    #[test]
    fn try_rejects_unsupported_expression_with_actionable_error() {
        let error = sql_to_logical_plan("SELECT TRY(LOWER(value)) FROM t").unwrap_err();
        assert!(error.to_string().contains(
            "TRY currently supports arithmetic, CAST, JSON_PARSE, JSON_FORMAT, and JSON_ARRAY_GET"
        ));
    }

    #[test]
    fn row_constructor_is_retained_as_a_typed_expression() {
        let plan = sql_to_logical_plan("SELECT ROW(id, name) FROM t").unwrap();
        let debug = format!("{plan:?}");
        assert!(debug.contains("Function { name: \"ROW\""));
    }

    #[test]
    fn row_field_access_lowers_to_row_field() {
        let plan = sql_to_logical_plan("SELECT (ROW(id, name)).field0 FROM t").unwrap();
        let debug = format!("{plan:?}");
        assert!(debug.contains("Function { name: \"ROW_FIELD\""));
    }

    #[test]
    fn row_subscript_lowers_to_strict_subscript() {
        let plan = sql_to_logical_plan("SELECT (ROW(id, name))[2] FROM t").unwrap();
        let debug = format!("{plan:?}");
        assert!(debug.contains("Function { name: \"SUBSCRIPT\""), "{debug}");
    }

    #[test]
    fn studio_bracketed_identifier_lowers_to_a_column() {
        let plan = sql_to_logical_plan("SELECT DISTINCT [year] FROM climate_energy.energy_annual")
            .unwrap();
        let debug = format!("{plan:?}");
        assert!(debug.contains("Column(\"year\")"), "{debug}");
        assert!(!debug.contains("name: \"ARRAY\""), "{debug}");
    }

    #[test]
    fn map_subscript_lowers_to_strict_subscript() {
        let plan = sql_to_logical_plan("SELECT MAP(ARRAY['a'], ARRAY[1])['a'] FROM t").unwrap();
        let debug = format!("{plan:?}");
        assert!(debug.contains("Function { name: \"SUBSCRIPT\""), "{debug}");
    }

    #[test]
    fn array_subscript_lowers_to_strict_subscript() {
        let plan = sql_to_logical_plan("SELECT ARRAY[10, 20][2] FROM t").unwrap();
        let debug = format!("{plan:?}");
        assert!(debug.contains("Function { name: \"SUBSCRIPT\""));
    }

    #[test]
    fn rejects_nested_aggregate_before_building_aggregate_plan() {
        let error = sql_to_logical_plan("SELECT SUM(SUM(1)) AS value").unwrap_err();
        assert!(error.to_string().contains("nested aggregation"), "{error}");
    }

    #[test]
    fn array_slice_lowers_to_array_slice_function() {
        let plan = sql_to_logical_plan("SELECT ARRAY[10, 20, 30][2:3] FROM t").unwrap();
        let debug = format!("{plan:?}");
        assert!(
            debug.contains("Function { name: \"ARRAY_SLICE\""),
            "{debug}"
        );
    }

    #[test]
    fn binds_named_parameters_as_typed_ast_literals() {
        let mut named = HashMap::new();
        named.insert("region".to_owned(), ScalarValue::Utf8("EU".to_owned()));
        named.insert("active".to_owned(), ScalarValue::Bool(true));
        let plan = sql_to_logical_plan_for_binder_with_parameter_bindings(
            "SELECT * FROM t WHERE region = :region AND active = :active",
            &[],
            &named,
        )
        .unwrap();
        let text = format!("{plan:?}");
        assert!(text.contains("Utf8(\"EU\")"));
        assert!(text.contains("Bool(true)"));
    }

    #[test]
    fn missing_named_parameters_fail_before_planning() {
        let mut named = HashMap::new();
        named.insert("other".to_owned(), ScalarValue::Utf8("EU".to_owned()));
        let error = sql_to_logical_plan_for_binder_with_parameter_bindings(
            "SELECT * FROM t WHERE region = :region",
            &[],
            &named,
        )
        .unwrap_err();
        assert!(error.to_string().contains("parameter :region is not bound"));
    }

    #[test]
    fn extra_positional_and_named_parameters_fail_before_planning() {
        let positional = sql_to_logical_plan_for_binder_with_parameters(
            "SELECT * FROM t WHERE id = ?",
            &[ScalarValue::Int64(1), ScalarValue::Int64(2)],
        )
        .unwrap_err();
        assert!(
            positional
                .to_string()
                .contains("received 2 positional values but the query binds 1")
        );

        let mut named = HashMap::new();
        named.insert("region".to_owned(), ScalarValue::Utf8("EU".to_owned()));
        named.insert("unused".to_owned(), ScalarValue::Utf8("x".to_owned()));
        let named = sql_to_logical_plan_for_binder_with_parameter_bindings(
            "SELECT * FROM t WHERE region = :region",
            &[],
            &named,
        )
        .unwrap_err();
        assert!(
            named
                .to_string()
                .contains("named parameter :unused was supplied but is not used")
        );
    }

    #[test]
    fn mixed_positional_parameter_styles_fail_before_planning() {
        for sql in [
            "SELECT * FROM t WHERE id = ? AND region = $2",
            "SELECT * FROM t WHERE id = $1 AND region = ?",
        ] {
            let error = sql_to_logical_plan_for_binder_with_parameters(
                sql,
                &[ScalarValue::Int64(1), ScalarValue::Utf8("EU".into())],
            )
            .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("cannot mix '?' and '$n' parameter placeholders"),
                "{sql}: {error}"
            );
        }
    }

    #[test]
    fn a_scalar_subquery_in_having_joins_the_aggregate_output() {
        let plan = sql_to_logical_plan(
            "SELECT k, sum(v) AS total FROM t GROUP BY k HAVING sum(v) > (SELECT sum(v) * 0.5 FROM t) AND count(*) > 1 ORDER BY total DESC",
        )
        .unwrap();
        let LogicalPlan::Sort { input, .. } = plan else {
            panic!("sort");
        };
        let LogicalPlan::Project { input, columns } = *input else {
            panic!("projection");
        };
        // Every aggregate is a named column above the join.
        assert_eq!(
            columns[1],
            Expr::Alias {
                expr: Box::new(Expr::Column("sum___kaveon_arg_0".into())),
                name: "total".into()
            }
        );
        let LogicalPlan::Filter { input, predicate } = *input else {
            panic!("HAVING filter");
        };
        assert_eq!(
            predicate,
            Expr::And(
                Box::new(Expr::BinaryOp {
                    left: Box::new(Expr::Column("sum___kaveon_arg_0".into())),
                    op: BinaryOp::Gt,
                    right: Box::new(Expr::Column("__kaveon_scalar_0".into())),
                }),
                Box::new(Expr::BinaryOp {
                    left: Box::new(Expr::Column("count_*".into())),
                    op: BinaryOp::Gt,
                    right: Box::new(Expr::Literal(ScalarValue::Int64(1))),
                }),
            )
        );
        let LogicalPlan::Join {
            left,
            right,
            join_type: JoinType::Left,
            condition: Some(Expr::Literal(ScalarValue::Bool(true))),
            ..
        } = *input
        else {
            panic!("the scalar joins the aggregate output");
        };
        assert!(matches!(*left, LogicalPlan::Aggregate { .. }));
        let LogicalPlan::Project { columns, .. } = *right else {
            panic!("scalar projection");
        };
        assert!(matches!(&columns[0], Expr::Alias { name, .. } if name == "__kaveon_scalar_0"));
    }

    #[test]
    fn parses_distinct() {
        let plan = sql_to_logical_plan("SELECT DISTINCT city FROM t").unwrap();
        match plan {
            LogicalPlan::Distinct { input } => {
                assert!(matches!(*input, LogicalPlan::Project { .. }));
            }
            _ => panic!("expected Distinct"),
        }
    }

    #[test]
    fn parses_offset() {
        let plan = sql_to_logical_plan("SELECT * FROM t LIMIT 10 OFFSET 5").unwrap();
        match plan {
            LogicalPlan::Limit { input, count: 10 } => match *input {
                LogicalPlan::Offset { count: 5, .. } => {}
                _ => panic!("expected Offset under Limit"),
            },
            _ => panic!("expected Limit"),
        }
    }

    #[test]
    fn fetch_first_rows_lowers_to_limit() {
        let plan = sql_to_logical_plan("SELECT * FROM t ORDER BY id FETCH FIRST 10 ROWS ONLY")
            .expect("FETCH FIRST should lower to a bounded plan");
        let LogicalPlan::Limit { input, count: 10 } = plan else {
            panic!("expected Limit");
        };
        assert!(matches!(*input, LogicalPlan::Sort { .. }));
    }

    #[test]
    fn fetch_percent_lowers_through_windows_and_with_ties_preserves_rank_semantics() {
        let percent = sql_to_logical_plan("SELECT * FROM t FETCH FIRST 10 PERCENT ROWS ONLY")
            .expect("FETCH PERCENT should lower through a bounded window");
        let debug = format!("{percent:?}");
        assert!(debug.contains("name: \"COUNT\""), "{debug}");
        assert!(debug.contains("name: \"ROW_NUMBER\""), "{debug}");
        assert!(debug.contains("name: \"CEIL\""), "{debug}");
        assert!(debug.contains("Float64(10.0)"), "{debug}");

        let plan = sql_to_logical_plan(
            "SELECT id, score FROM t ORDER BY score DESC FETCH FIRST 2 ROWS WITH TIES",
        )
        .expect("FETCH WITH TIES should lower through rank");
        let debug = format!("{plan:?}");
        assert!(debug.contains("WindowFunction"), "{debug}");
        assert!(debug.contains("__kaveon_window_"), "{debug}");
        assert!(debug.contains("Filter"), "{debug}");
        assert!(debug.contains("Sort"), "{debug}");

        let offset = sql_to_logical_plan(
            "SELECT id FROM t ORDER BY score OFFSET 3 ROWS FETCH NEXT 2 ROWS WITH TIES",
        )
        .expect("offset with ties should be accepted");
        let debug = format!("{offset:?}");
        assert!(
            debug.contains("Int64(5)"),
            "rank boundary must include offset: {debug}"
        );
        assert!(
            debug.contains("count: 3"),
            "offset must apply after ties: {debug}"
        );
    }

    #[test]
    fn limit_all_keeps_the_input_unbounded() {
        let plan = sql_to_logical_plan("SELECT * FROM t ORDER BY id LIMIT ALL").unwrap();
        assert!(matches!(plan, LogicalPlan::Sort { .. }));
        assert!(!format!("{plan:?}").contains("Limit"));
    }

    #[test]
    fn a_limit_over_an_offset_over_a_sort_is_a_top_n() {
        let plan = sql_to_logical_plan("SELECT a FROM t ORDER BY a OFFSET 5 LIMIT 10").unwrap();
        let top_n = plan.top_n().expect("top-n shape");
        assert_eq!((top_n.skip, top_n.fetch, top_n.retained()), (5, 10, 15));
        assert!(matches!(top_n.input, LogicalPlan::Project { .. }));
        let plain = sql_to_logical_plan("SELECT a FROM t ORDER BY a LIMIT 10").unwrap();
        assert_eq!(plain.top_n().map(|t| (t.skip, t.fetch)), Some((0, 10)));
        assert!(
            sql_to_logical_plan("SELECT a FROM t LIMIT 10 OFFSET 5")
                .unwrap()
                .top_n()
                .is_none()
        );
        assert!(
            sql_to_logical_plan("SELECT a FROM t ORDER BY a OFFSET 5")
                .unwrap()
                .top_n()
                .is_none()
        );
    }

    #[test]
    fn parses_union_all() {
        let plan = sql_to_logical_plan("SELECT a FROM t1 UNION ALL SELECT b FROM t2").unwrap();
        assert!(matches!(plan, LogicalPlan::Union { all: true, .. }));
    }

    #[test]
    fn lowers_basic_grouping_sets_to_union_all_aggregates() {
        let plan = sql_to_logical_plan(
            "SELECT region, platform, COUNT(*) FROM events GROUP BY GROUPING SETS ((region), (platform))",
        )
        .unwrap();
        let debug = format!("{plan:?}");
        assert!(
            debug.contains("Union"),
            "expected UNION ALL branches: {debug}"
        );
        assert_eq!(debug.matches("Aggregate").count(), 2, "{debug}");
        assert!(debug.contains("region"), "{debug}");
        assert!(debug.contains("platform"), "{debug}");
    }

    #[test]
    fn expands_cube_and_rollup_into_union_all_aggregates() {
        for sql in [
            "SELECT region, platform, COUNT(*) FROM events GROUP BY CUBE (region, platform)",
            "SELECT region, platform, COUNT(*) FROM events GROUP BY ROLLUP (region, platform)",
        ] {
            let plan = sql_to_logical_plan(sql).unwrap();
            let debug = format!("{plan:?}");
            assert!(debug.contains("Union"), "{sql}: {debug}");
            assert!(debug.matches("Aggregate").count() >= 3, "{sql}: {debug}");
        }
    }

    #[test]
    fn grouping_sets_keep_ordinary_keys_in_every_branch() {
        let plan = sql_to_logical_plan(
            "SELECT region, platform, COUNT(*) FROM events GROUP BY region, GROUPING SETS ((platform), ())",
        )
        .unwrap();
        let debug = format!("{plan:?}");
        assert_eq!(debug.matches("Aggregate").count(), 2, "{debug}");
        assert!(debug.contains("region"), "{debug}");
        assert!(debug.contains("platform"), "{debug}");
    }

    #[test]
    fn grouping_sets_supports_the_grand_total_form() {
        let plan =
            sql_to_logical_plan("SELECT COUNT(*) FROM events GROUP BY GROUPING SETS (())").unwrap();
        let debug = format!("{plan:?}");
        assert_eq!(debug.matches("Aggregate").count(), 1, "{debug}");
    }

    #[test]
    fn grouping_sets_branch_expansion_is_bounded() {
        let sets = std::iter::repeat_n("(region)", 4097)
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!("SELECT COUNT(*) FROM events GROUP BY GROUPING SETS ({sets})");
        let error = sql_to_logical_plan(&sql).unwrap_err();
        assert!(error.to_string().contains("maximum 4096"), "{error}");
    }

    #[test]
    fn grouping_metadata_uses_branch_specific_grouping_flags() {
        let plan = sql_to_logical_plan(
            "SELECT region, GROUPING(region), COUNT(*) FROM events GROUP BY GROUPING SETS ((region), ())",
        )
        .unwrap();
        let debug = format!("{plan:?}");
        assert!(debug.contains("__kaveon_grouping_region"), "{debug}");
        assert!(debug.contains("data_type: Int32"), "{debug}");
        assert!(debug.contains("Cast {"), "{debug}");
        assert!(!debug.contains("name: \"GROUPING\""), "{debug}");
    }

    #[test]
    fn grouping_id_combines_branch_flags_in_trino_bit_order() {
        let plan = sql_to_logical_plan(
            "SELECT GROUPING_ID(region, platform), COUNT(*) FROM events GROUP BY CUBE (region, platform)",
        )
        .unwrap();
        let debug = format!("{plan:?}");
        assert!(debug.contains("__kaveon_grouping_region"), "{debug}");
        assert!(debug.contains("__kaveon_grouping_platform"), "{debug}");
        assert!(debug.contains("data_type: Int32"), "{debug}");
        assert!(!debug.contains("name: \"GROUPING_ID\""), "{debug}");
    }

    #[test]
    fn grouping_multi_argument_form_uses_grouping_id_bit_order() {
        let plan = sql_to_logical_plan(
            "SELECT GROUPING(region, platform), COUNT(*) FROM events GROUP BY CUBE (region, platform)",
        )
        .unwrap();
        let debug = format!("{plan:?}");
        assert!(debug.contains("__kaveon_grouping_region"), "{debug}");
        assert!(debug.contains("__kaveon_grouping_platform"), "{debug}");
        assert!(debug.contains("data_type: Int32"), "{debug}");
        assert!(!debug.contains("name: \"GROUPING\""), "{debug}");
        assert!(!debug.contains("name: \"GROUPING_ID\""), "{debug}");
    }

    #[test]
    fn having_aggregate_alias_is_reported_as_column_not_found() {
        let error = sql_to_logical_plan(
            "SELECT k, COUNT(*) AS n FROM (VALUES ('a'), ('a'), ('b')) AS t(k) GROUP BY k HAVING n > 1 ORDER BY k",
        )
        .unwrap_err();
        assert!(matches!(error, KaveonError::ColumnNotFound(ref name) if name == "n"));
    }

    #[test]
    fn parses_cte() {
        let plan = sql_to_logical_plan(
            "WITH active AS (SELECT * FROM users WHERE status = 'active') SELECT * FROM active",
        )
        .unwrap();
        match plan {
            LogicalPlan::Filter { .. } => {}
            _ => panic!("expected CTE to inline as Filter (from WHERE in CTE body)"),
        }
    }

    #[test]
    fn parses_string_concat_operator() {
        let plan = sql_to_logical_plan("SELECT a || b FROM t").unwrap();
        match plan {
            LogicalPlan::Project { columns, .. } => {
                assert!(matches!(
                    columns[0],
                    Expr::BinaryOp {
                        op: BinaryOp::StringConcat,
                        ..
                    }
                ));
            }
            _ => panic!("expected Project"),
        }
    }

    #[test]
    fn parses_ilike() {
        let plan = sql_to_logical_plan("SELECT * FROM t WHERE name ILIKE '%foo%'").unwrap();
        match plan {
            LogicalPlan::Filter { predicate, .. } => {
                assert!(matches!(
                    predicate,
                    Expr::Like {
                        case_insensitive: true,
                        ..
                    }
                ));
            }
            _ => panic!("expected Filter"),
        }
    }

    #[test]
    fn parses_scalar_functions() {
        let plan = sql_to_logical_plan("SELECT UPPER(name), LENGTH(name) FROM t").unwrap();
        match plan {
            LogicalPlan::Project { columns, .. } => {
                assert_eq!(columns.len(), 2);
                assert!(matches!(columns[0], Expr::Function { ref name, .. } if name == "UPPER"));
                assert!(matches!(columns[1], Expr::Function { ref name, .. } if name == "LENGTH"));
            }
            _ => panic!("expected Project"),
        }
    }

    #[test]
    fn lowers_common_tsql_scalar_aliases() {
        let plan = sql_to_logical_plan(
            "SELECT ISNULL(name, 'unknown'), DATEADD(dd, 1, event_date), DATEADD(dw, 1, event_date), DATEADD(dy, 1, event_date), DATEDIFF(dd, start_date, end_date), DATEPART(yyyy, event_date), DATEPART(dw, event_date), DATEPART(dy, event_date), DATEPART(iso_week, event_date), GETDATE(), SYSDATETIME() FROM t",
        )
        .expect("common T-SQL scalar aliases should lower");
        let rendered = format!("{plan:?}");
        assert!(rendered.contains("ISNULL"), "{rendered}");
        assert!(rendered.contains("DATE_ADD_DAYS"), "{rendered}");
        assert!(rendered.contains("DATE_DIFF"), "{rendered}");
        assert!(rendered.contains("DATE_PART_TSQL"), "{rendered}");
        assert_eq!(rendered.matches("TimestampMicros").count(), 2, "{rendered}");
    }

    #[test]
    fn lowers_tsql_year_month_day_aliases_to_date_part() {
        let plan = sql_to_logical_plan(
            "SELECT YEAR(event_date), MONTH(event_date), DAY(event_date) FROM t",
        )
        .expect("YEAR/MONTH/DAY should lower to DATE_PART");
        let rendered = format!("{plan:?}");
        assert_eq!(rendered.matches("DATE_PART").count(), 3, "{rendered}");
        assert!(rendered.contains("Utf8(\"YEAR\")"), "{rendered}");
        assert!(rendered.contains("Utf8(\"MONTH\")"), "{rendered}");
        assert!(rendered.contains("Utf8(\"DAY\")"), "{rendered}");
        assert!(sql_to_logical_plan("SELECT YEAR(event_date, 1) FROM t").is_err());
    }

    #[test]
    fn statement_clock_preserves_zone_and_sql_server_precision() {
        let plan = sql_to_logical_plan(
            "SELECT now(), CURRENT_TIMESTAMP, GETDATE(), SYSUTCDATETIME() FROM t",
        )
        .unwrap();
        let LogicalPlan::Project { columns, .. } = plan else {
            panic!("expected projection")
        };
        let clocks = columns
            .iter()
            .map(|column| {
                let Expr::Cast {
                    expr,
                    data_type: CastTarget::TimestampMicros { with_timezone },
                } = column
                else {
                    panic!("unexpected clock {column:?}")
                };
                let Expr::Literal(ScalarValue::Int64(value)) = expr.as_ref() else {
                    panic!("expected literal")
                };
                (*value, *with_timezone)
            })
            .collect::<Vec<_>>();
        let instant = clocks[2].0;
        let millis = instant.div_euclid(1000) * 1000;
        assert_eq!(
            clocks,
            [
                (millis, true),
                (millis, true),
                (instant, false),
                (instant, false)
            ]
        );
    }

    #[test]
    fn current_timestamp_aliases_share_one_planned_literal() {
        let plan = sql_to_logical_plan(
            "SELECT GETDATE() AS local_now, SYSDATETIME() AS precise_now FROM t",
        )
        .expect("current timestamp aliases should lower");
        let LogicalPlan::Project { columns, .. } = plan else {
            panic!("expected projection");
        };
        let values = columns
            .iter()
            .map(|expr| match expr {
                Expr::Alias { expr, .. } => expr.as_ref(),
                other => other,
            })
            .map(|expr| match expr {
                Expr::Cast {
                    expr,
                    data_type:
                        CastTarget::TimestampMicros {
                            with_timezone: false,
                        },
                } => match expr.as_ref() {
                    Expr::Literal(ScalarValue::Int64(value)) => *value,
                    other => panic!("expected timestamp literal, got {other:?}"),
                },
                other => panic!("expected timestamp cast, got {other:?}"),
            })
            .collect::<Vec<_>>();
        assert_eq!(values.len(), 2);
        assert_eq!(values[0], values[1]);
    }

    #[test]
    fn lowers_tsql_parsename_as_a_bounded_scalar_function() {
        let plan = sql_to_logical_plan(
            "SELECT PARSENAME('server.database.schema.object', 1), PARSENAME(name, part) FROM t",
        )
        .expect("PARSENAME should remain a bounded scalar function");
        let rendered = format!("{plan:?}");
        assert!(rendered.contains("PARSENAME"), "{rendered}");
    }

    #[test]
    fn lowers_tsql_datalength_as_bounded_scalar_function() {
        let plan = sql_to_logical_plan("SELECT DATALENGTH(name) FROM t")
            .expect("DATALENGTH should lower as a scalar function");
        let rendered = format!("{plan:?}");
        assert!(rendered.contains("DATALENGTH"), "{rendered}");
    }

    #[test]
    fn lowers_tsql_choose_to_null_preserving_case() {
        let plan = sql_to_logical_plan("SELECT CHOOSE(2, region, industry, platform) FROM t")
            .expect("CHOOSE should lower through CASE");
        let rendered = format!("{plan:?}");
        assert!(rendered.contains("when_then"), "{rendered}");
        assert!(rendered.contains("Int64(2)"), "{rendered}");
        assert!(sql_to_logical_plan("SELECT CHOOSE(1) FROM t").is_err());
    }

    #[test]
    fn lowers_tsql_iif_to_searched_case() {
        let plan =
            sql_to_logical_plan("SELECT IIF(actions > 10, region, 'small') AS bucket FROM t")
                .expect("IIF should lower through searched CASE");
        let debug = format!("{plan:?}");
        assert!(debug.contains("Case"), "{debug}");
        assert!(sql_to_logical_plan("SELECT IIF(actions > 10, region) FROM t").is_err());
    }

    #[test]
    fn lowers_tsql_replicate_to_bounded_repeat() {
        let plan = sql_to_logical_plan("SELECT REPLICATE(name, 2) FROM t")
            .expect("REPLICATE should lower through the bounded repeat operator");
        let rendered = format!("{plan:?}");
        assert!(rendered.contains("REPEAT"), "{rendered}");
        let negative = sql_to_logical_plan("SELECT REPLICATE(name, -1) FROM t")
            .expect("negative row-local REPLICATE counts should lower to NULL semantics");
        assert!(format!("{negative:?}").contains("Case"));
        let dynamic = sql_to_logical_plan("SELECT REPLICATE(name, actions) FROM t")
            .expect("row-local BIGINT REPLICATE counts should lower");
        let dynamic = format!("{dynamic:?}");
        assert!(dynamic.contains("REPEAT"), "{dynamic}");
        assert!(dynamic.contains("Case"), "{dynamic}");
        sql_to_logical_plan("SELECT REPLICATE(name, actions - 1) FROM t")
            .expect("row-local arithmetic REPLICATE counts should lower");
        assert!(sql_to_logical_plan("SELECT REPLICATE(name, COUNT(*)) FROM t").is_err());
    }

    #[test]
    fn lowers_bounded_string_agg_to_mergeable_aggregate() {
        let plan = sql_to_logical_plan("SELECT STRING_AGG(name, ',') FROM t")
            .expect("literal-separator STRING_AGG should be planner-qualified");
        let rendered = format!("{plan:?}");
        assert!(rendered.contains("StringAgg"), "{rendered}");
        assert!(rendered.contains("Utf8(\",\")"), "{rendered}");
        assert!(sql_to_logical_plan("SELECT STRING_AGG(name, separator) FROM t").is_err());
        let distinct = sql_to_logical_plan("SELECT STRING_AGG(DISTINCT name, ',') FROM t")
            .expect("DISTINCT STRING_AGG should lower through a distinct projection");
        let distinct = format!("{distinct:?}");
        assert!(distinct.contains("Distinct"), "{distinct}");
        assert!(distinct.contains("distinct: false"), "{distinct}");
        assert!(
            sql_to_logical_plan("SELECT STRING_AGG(DISTINCT name, ','), COUNT(*) FROM t").is_err()
        );
        let filter_plan =
            sql_to_logical_plan("SELECT STRING_AGG(name, ',') FILTER (WHERE actions > 10) FROM t")
                .expect("STRING_AGG FILTER should lower through the null-preserving argument path");
        assert!(format!("{filter_plan:?}").contains("StringAgg"));
        let listagg =
            sql_to_logical_plan("SELECT LISTAGG(name, ',') WITHIN GROUP (ORDER BY name) FROM t")
                .expect("LISTAGG should use the globally ordered aggregate state");
        let listagg = format!("{listagg:?}");
        assert!(
            listagg.contains("ArrayAgg") && listagg.contains("__KAVEON_LISTAGG"),
            "{listagg}"
        );
        assert!(
            listagg.contains(r#"order_by: [(Column("name"), true, false)]"#),
            "{listagg}"
        );
        let listagg_default =
            sql_to_logical_plan("SELECT LISTAGG(name) WITHIN GROUP (ORDER BY name) FROM t")
                .expect("LISTAGG should default its separator to the empty string");
        assert!(
            format!("{listagg_default:?}").contains("Utf8(\"\")"),
            "{listagg_default:?}"
        );
        assert!(
            sql_to_logical_plan(
                "SELECT LISTAGG(name, ',') WITHIN GROUP (ORDER BY name) ON OVERFLOW TRUNCATE"
            )
            .is_err(),
            "LISTAGG overflow clauses must precede WITHIN GROUP"
        );
    }

    #[test]
    fn lowers_bounded_ordered_string_agg_and_rejects_unsafe_order_keys() {
        let ascending =
            sql_to_logical_plan("SELECT STRING_AGG(name, ',') WITHIN GROUP (ORDER BY name) FROM t")
                .expect("ordered STRING_AGG should lower");
        assert!(format!("{ascending:?}").contains("order_desc: Some(false)"));
        let descending = sql_to_logical_plan(
            "SELECT STRING_AGG(name, ',') WITHIN GROUP (ORDER BY name DESC) FROM t",
        )
        .expect("descending ordered STRING_AGG should lower");
        assert!(format!("{descending:?}").contains("order_desc: Some(true)"));
        assert!(
            sql_to_logical_plan(
                "SELECT STRING_AGG(name, ',') WITHIN GROUP (ORDER BY actions) FROM t"
            )
            .is_err()
        );
        assert!(
            sql_to_logical_plan(
                "SELECT STRING_AGG(name, ',') WITHIN GROUP (ORDER BY name, actions) FROM t"
            )
            .is_err()
        );
    }

    #[test]
    fn trim_function_forms_match_standard_character_sets() {
        for (function, direction) in [
            ("trim", "BOTH"),
            ("ltrim", "LEADING"),
            ("rtrim", "TRAILING"),
        ] {
            let project = |expr: &str| {
                let plan = sql_to_logical_plan(&format!("SELECT {expr} FROM t")).unwrap();
                let LogicalPlan::Project { columns, .. } = plan else {
                    panic!("expected Project");
                };
                columns
            };
            assert_eq!(
                project(&format!("{function} (lower(name), 'é,')")),
                project(&format!("TRIM({direction} 'é,' FROM lower(name))"))
            );
            assert!(
                matches!(&project(&format!("{function}(name)"))[0], Expr::Function { name, args } if name.eq_ignore_ascii_case(function) && args.len() == 1)
            );
            assert!(
                sql_to_logical_plan(&format!("SELECT {function}(name, 'a', 'b') FROM t")).is_err()
            );
        }
    }

    #[test]
    fn lowers_tsql_trim_both_character_set() {
        let plan = sql_to_logical_plan("SELECT TRIM(BOTH 'x' FROM name) FROM t")
            .expect("TRIM BOTH character set should lower");
        let rendered = format!("{plan:?}");
        assert!(rendered.contains("TRIM_CHARS"), "{rendered}");
        let leading = sql_to_logical_plan("SELECT TRIM(LEADING 'x' FROM name) FROM t")
            .expect("TRIM LEADING character set should lower");
        assert!(format!("{leading:?}").contains("TRIM_LEADING_CHARS"));
        let trailing = sql_to_logical_plan("SELECT TRIM(TRAILING 'x' FROM name) FROM t")
            .expect("TRIM TRAILING character set should lower");
        assert!(format!("{trailing:?}").contains("TRIM_TRAILING_CHARS"));
    }

    #[test]
    fn lowers_tsql_eomonth_to_typed_date_operators() {
        let plan =
            sql_to_logical_plan("SELECT EOMONTH(event_date), EOMONTH(event_timestamp, 2) FROM t")
                .expect("EOMONTH should lower through typed date operators");
        let rendered = format!("{plan:?}");
        assert!(rendered.contains("DATE_ADD_DAYS"), "{rendered}");
        assert!(rendered.contains("DATE_ADD_MONTHS"), "{rendered}");
        assert!(rendered.contains("DATE_TRUNC"), "{rendered}");
        assert!(rendered.contains("Date32"), "{rendered}");
        let dynamic = sql_to_logical_plan("SELECT EOMONTH(event_date, actions - 20) FROM t")
            .expect("EOMONTH should accept a row-local month offset");
        assert!(format!("{dynamic:?}").contains("DATE_ADD_MONTHS"));
        assert!(sql_to_logical_plan("SELECT EOMONTH(d, 1, 2) FROM t").is_err());
    }

    #[test]
    fn lowers_tsql_datetrunc_to_date_trunc() {
        let plan = sql_to_logical_plan("SELECT DATETRUNC(month, event_date) FROM t")
            .expect("DATETRUNC should share the bounded DATE_TRUNC path");
        assert!(format!("{plan:?}").contains("DATE_TRUNC"));
    }

    #[test]
    fn lowers_tsql_datefromparts_to_date_operator() {
        let plan = sql_to_logical_plan("SELECT DATEFROMPARTS(2024, 2, 29) FROM t")
            .expect("DATEFROMPARTS should canonicalize to the vectorized date operator");
        assert!(format!("{plan:?}").contains("DATE_FROM_PARTS"));
    }

    #[test]
    fn lowers_tsql_datetimefromparts_to_typed_timestamp_operators() {
        let plan =
            sql_to_logical_plan("SELECT DATETIMEFROMPARTS(2024, 2, 29, 12, 34, 56, 789) FROM t")
                .expect("DATETIMEFROMPARTS should lower to typed timestamp operators");
        let rendered = format!("{plan:?}");
        assert!(rendered.contains("DATE_FROM_PARTS"), "{rendered}");
        assert!(rendered.contains("DATE_ADD_SECONDS"), "{rendered}");
        assert!(rendered.contains("DATE_ADD_MILLISECONDS"), "{rendered}");
        assert!(rendered.contains("TimestampMicros"), "{rendered}");
        assert!(sql_to_logical_plan("SELECT DATETIMEFROMPARTS(2024, 2, 29) FROM t").is_err());
    }

    #[test]
    fn lowers_tsql_smalldatetimefromparts_to_minute_timestamp() {
        let plan = sql_to_logical_plan("SELECT SMALLDATETIMEFROMPARTS(2024, 2, 29, 12, 34) FROM t")
            .expect("SMALLDATETIMEFROMPARTS should lower to timestamp operators");
        let rendered = format!("{plan:?}");
        assert!(rendered.contains("DATE_FROM_PARTS"), "{rendered}");
        assert!(rendered.contains("DATE_ADD_SECONDS"), "{rendered}");
        assert!(rendered.contains("TimestampMicros"), "{rendered}");
        assert!(sql_to_logical_plan("SELECT SMALLDATETIMEFROMPARTS(2024, 2, 29) FROM t").is_err());
    }

    #[test]
    fn lowers_tsql_datetime2fromparts_with_bounded_precision() {
        let plan = sql_to_logical_plan(
            "SELECT DATETIME2FROMPARTS(2024, 2, 29, 12, 34, 56, 789, 3) FROM t",
        )
        .expect("DATETIME2FROMPARTS should lower to timestamp operators");
        let rendered = format!("{plan:?}");
        assert!(rendered.contains("DATE_FROM_PARTS"), "{rendered}");
        assert!(rendered.contains("DATE_ADD_SECONDS"), "{rendered}");
        assert!(rendered.contains("DATE_ADD_MILLISECONDS"), "{rendered}");
        assert!(rendered.contains("TimestampMicros"), "{rendered}");
        let precision_four = sql_to_logical_plan(
            "SELECT DATETIME2FROMPARTS(2024, 2, 29, 12, 34, 56, 7890, 4) FROM t",
        )
        .expect("precision 4 should use microsecond timestamp arithmetic");
        assert!(format!("{precision_four:?}").contains("DATE_ADD_MICROSECONDS"));
        let precision_six = sql_to_logical_plan(
            "SELECT DATETIME2FROMPARTS(2024, 2, 29, 12, 34, 56, 789123, 6) FROM t",
        )
        .expect("precision 6 should use microsecond timestamp arithmetic");
        assert!(format!("{precision_six:?}").contains("DATE_ADD_MICROSECONDS"));
        assert!(
            sql_to_logical_plan(
                "SELECT DATETIME2FROMPARTS(2024, 2, 29, 12, 34, 56, 7890123, 7) FROM t"
            )
            .is_err()
        );
        assert!(sql_to_logical_plan("SELECT DATETIME2FROMPARTS(2024, 2, 29) FROM t").is_err());
    }

    #[test]
    fn lowers_tsql_timefromparts_to_typed_time_operator() {
        let plan = sql_to_logical_plan("SELECT TIMEFROMPARTS(12, 34, 56, 789, 3) FROM t")
            .expect("TIMEFROMPARTS should lower to the typed time operator");
        let rendered = format!("{plan:?}");
        assert!(rendered.contains("TIME_FROM_PARTS"), "{rendered}");
        assert!(sql_to_logical_plan("SELECT TIMEFROMPARTS(12, 34, 56) FROM t").is_err());
    }

    #[test]
    fn lowers_time_casts_to_microsecond_time_targets() {
        let cast = sql_to_logical_plan("SELECT CAST(value AS TIME) FROM t")
            .expect("TIME casts should lower");
        let rendered = format!("{cast:?}");
        assert!(rendered.contains("TimeMicros"), "{rendered}");

        let try_cast = sql_to_logical_plan("SELECT TRY_CAST(value AS TIME) FROM t")
            .expect("TRY_CAST TIME should lower");
        assert!(format!("{try_cast:?}").contains("TRY_CAST_TIME"));
    }

    #[test]
    fn lowers_tsql_datetimeoffsetfromparts_to_utc_timestamp() {
        let plan = sql_to_logical_plan(
            "SELECT DATETIMEOFFSETFROMPARTS(2024, 2, 29, 12, 34, 56, 789, 3, 5, 30) FROM t",
        )
        .expect("DATETIMEOFFSETFROMPARTS should lower to a UTC timestamp");
        let rendered = format!("{plan:?}");
        assert!(rendered.contains("DATE_ADD_SECONDS"), "{rendered}");
        assert!(rendered.contains("DATE_ADD_MICROSECONDS"), "{rendered}");
        assert!(rendered.contains("NORMALIZE_UTC_TIMESTAMP"), "{rendered}");
        assert!(
            sql_to_logical_plan(
                "SELECT DATETIMEOFFSETFROMPARTS(2024, 2, 29, 12, 34, 56, 7890, 7, 5, 30) FROM t"
            )
            .is_err()
        );
        assert!(
            sql_to_logical_plan(
                "SELECT DATETIMEOFFSETFROMPARTS(2024, 2, 29, 12, 34, 56, 789, 3, 14, 1) FROM t"
            )
            .is_err()
        );
    }

    #[test]
    fn lowers_tsql_datename_to_normalized_date_name() {
        let plan = sql_to_logical_plan("SELECT DATENAME(mm, event_date) FROM t")
            .expect("DATENAME should normalize its unquoted datepart");
        let rendered = format!("{plan:?}");
        assert!(rendered.contains("DATE_NAME"), "{rendered}");
        assert!(rendered.contains("month"), "{rendered}");
    }

    #[test]
    fn bounded_date_bucket_lowers_literal_widths_and_row_local_widths() {
        let plan = sql_to_logical_plan("SELECT DATE_BUCKET(month, 1, event_date) FROM t")
            .expect("width-one DATE_BUCKET should lower");
        let rendered = format!("{plan:?}");
        assert!(rendered.contains("DATE_TRUNC"), "{rendered}");
        let plan = sql_to_logical_plan("SELECT DATE_BUCKET(month, 3, event_date) FROM t")
            .expect("positive literal wider DATE_BUCKET should lower");
        let rendered = format!("{plan:?}");
        assert!(rendered.contains("DATE_DIFF"), "{rendered}");
        assert!(rendered.contains("MOD"), "{rendered}");
        assert!(rendered.contains("DATE_ADD_MONTHS"), "{rendered}");
        let week_plan = sql_to_logical_plan("SELECT DATE_BUCKET(week, 2, event_date) FROM t")
            .expect("DATE_BUCKET week should lower through day arithmetic");
        let week_rendered = format!("{week_plan:?}");
        assert!(week_rendered.contains("DATE_DIFF"), "{week_rendered}");
        assert!(week_rendered.contains("DATE_ADD_DAYS"), "{week_rendered}");
        assert!(
            week_rendered.contains("Int64(14)"),
            "two weeks must use fourteen day units: {week_rendered}"
        );
        let year_plan = sql_to_logical_plan("SELECT DATE_BUCKET(year, 2, event_date) FROM t")
            .expect("year DATE_BUCKET should normalize to months");
        let year_rendered = format!("{year_plan:?}");
        assert!(
            year_rendered.contains("Int64(24)"),
            "two years must use twenty-four month units: {year_rendered}"
        );
        let hour_plan = sql_to_logical_plan(
            "SELECT DATE_BUCKET(hour, 2, CAST(event_date AS TIMESTAMP)) FROM t",
        )
        .expect("hour DATE_BUCKET should lower through seconds");
        let hour_rendered = format!("{hour_plan:?}");
        assert!(
            hour_rendered.contains("Int64(3600)"),
            "hour buckets must use seconds in the add operator: {hour_rendered}"
        );
        let error = sql_to_logical_plan("SELECT DATE_BUCKET(month, 0, event_date) FROM t")
            .expect_err("non-positive buckets must remain unqualified");
        assert!(error.to_string().contains("positive literal"));
        let plan = sql_to_logical_plan("SELECT DATE_BUCKET(month, width, event_date) FROM t")
            .expect("row-local widths should lower with a runtime guard");
        let rendered = format!("{plan:?}");
        assert!(rendered.contains("IsNull"), "{rendered}");
        assert!(rendered.contains("DATE_DIFF"), "{rendered}");
        let plan = sql_to_logical_plan(
            "SELECT DATE_BUCKET(month, 1, event_date, DATE '2020-02-15') FROM t",
        )
        .expect("typed custom origins should lower");
        let custom_rendered = format!("{plan:?}");
        assert!(custom_rendered.contains("DATE_DIFF"), "{custom_rendered}");
        assert!(
            custom_rendered.contains("BinaryOp { left: Function { name: \"DATE_DIFF\""),
            "custom origins must offset the origin by the whole bucket: {custom_rendered}"
        );
        let timestamp_origin_plan = sql_to_logical_plan(
            "SELECT DATE_BUCKET(month, 1, event_date, TIMESTAMP '2020-02-15 12:34:56') FROM t",
        )
        .expect("calendar DATE_BUCKET should normalize a timestamp origin to DATE");
        let timestamp_origin_rendered = format!("{timestamp_origin_plan:?}");
        assert!(
            timestamp_origin_rendered.contains("data_type: Date32"),
            "calendar origins should use the date arithmetic domain: {timestamp_origin_rendered}"
        );
        let plan =
            sql_to_logical_plan("SELECT DATE_BUCKET(month, width, event_date, origin_date) FROM t")
                .expect("row-local custom origins should lower");
        let rendered = format!("{plan:?}");
        assert!(rendered.contains("DATE_DIFF"), "{rendered}");
        assert!(rendered.contains("origin_date"), "{rendered}");
        for unit in ["millisecond", "microsecond"] {
            let plan = sql_to_logical_plan(&format!(
                "SELECT DATE_BUCKET({unit}, 250, CAST(event_date AS TIMESTAMP)) FROM t"
            ))
            .expect("subsecond DATE_BUCKET should lower for timestamp inputs");
            let rendered = format!("{plan:?}");
            assert!(rendered.contains("DATE_DIFF"), "{rendered}");
            assert!(
                rendered.contains("DATE_ADD_MILLISECONDS")
                    || rendered.contains("DATE_ADD_MICROSECONDS"),
                "{rendered}"
            );
        }
        let error = sql_to_logical_plan(
            "SELECT DATE_BUCKET(nanosecond, 1, CAST(event_date AS TIMESTAMP)) FROM t",
        )
        .expect_err("nanosecond DATE_BUCKET requires a nanosecond execution type");
        assert!(error.to_string().contains("does not support datepart"));
    }

    #[test]
    fn lowers_tsql_isdate_to_normalized_is_date() {
        let plan = sql_to_logical_plan("SELECT ISDATE(value) FROM t")
            .expect("ISDATE should lower through the bounded date predicate");
        assert!(format!("{plan:?}").contains("IS_DATE"));
    }

    #[test]
    fn lowers_tsql_isnumeric_to_normalized_is_numeric() {
        let plan = sql_to_logical_plan("SELECT ISNUMERIC(value) FROM t")
            .expect("ISNUMERIC should lower through the bounded numeric predicate");
        assert!(format!("{plan:?}").contains("IS_NUMERIC"));
    }

    #[test]
    fn lowers_tsql_isjson_to_normalized_is_json() {
        let plan = sql_to_logical_plan("SELECT ISJSON(payload) FROM t")
            .expect("ISJSON should lower through the bounded JSON predicate");
        assert!(format!("{plan:?}").contains("IS_JSON"));
    }

    #[test]
    fn accepts_tsql_json_value_and_json_query_text_forms() {
        let plan = sql_to_logical_plan(
            "SELECT JSON_VALUE(payload, '$.customer.id'), JSON_QUERY(payload, '$.customer') FROM t",
        )
        .expect("SQL Server JSON_VALUE/JSON_QUERY text forms should lower");
        let rendered = format!("{plan:?}");
        assert!(rendered.contains("JSON_VALUE"), "{rendered}");
        assert!(rendered.contains("JSON_QUERY"), "{rendered}");
    }

    #[test]
    fn lowers_bounded_tsql_percentile_cont_window() {
        let plan = sql_to_logical_plan(
            "SELECT PERCENTILE_CONT(0.5) WITHIN GROUP (ORDER BY value) OVER (PARTITION BY region) FROM t",
        )
        .expect("bounded PERCENTILE_CONT should lower through the window path");
        let rendered = format!("{plan:?}");
        assert!(rendered.contains("PERCENTILE_CONT"), "{rendered}");
        assert!(rendered.contains("region"), "{rendered}");
    }

    #[test]
    fn lowers_bounded_tsql_percentile_disc_window() {
        let plan = sql_to_logical_plan(
            "SELECT PERCENTILE_DISC(0.5) WITHIN GROUP (ORDER BY value) OVER (PARTITION BY region) FROM t",
        )
        .expect("bounded PERCENTILE_DISC should lower through the window path");
        assert!(format!("{plan:?}").contains("PERCENTILE_DISC"));
    }

    #[test]
    fn lowers_partitioned_percent_rank_and_cume_dist_windows() {
        for (sql, marker) in [
            (
                "SELECT PERCENT_RANK() OVER (PARTITION BY region ORDER BY value) FROM t",
                "PERCENT_RANK",
            ),
            (
                "SELECT CUME_DIST() OVER (PARTITION BY region ORDER BY value) FROM t",
                "CUME_DIST",
            ),
        ] {
            let plan = sql_to_logical_plan(sql)
                .expect("partitioned ranking window should lower through the window path");
            assert!(format!("{plan:?}").contains(marker));
        }
    }

    #[test]
    fn lowers_partitioned_rank_dense_rank_and_ntile_windows() {
        for (sql, marker) in [
            (
                "SELECT RANK() OVER (PARTITION BY region ORDER BY value) FROM t",
                "RANK",
            ),
            (
                "SELECT DENSE_RANK() OVER (PARTITION BY region ORDER BY value) FROM t",
                "DENSE_RANK",
            ),
            (
                "SELECT NTILE(4) OVER (PARTITION BY region ORDER BY value) FROM t",
                "NTILE",
            ),
        ] {
            let plan = sql_to_logical_plan(sql)
                .expect("partitioned ranking window should lower through the window path");
            assert!(format!("{plan:?}").contains(marker));
        }
    }

    #[test]
    fn lowers_partitioned_value_windows() {
        for (sql, marker) in [
            (
                "SELECT LAG(value, 1) OVER (PARTITION BY region ORDER BY value) FROM t",
                "LAG",
            ),
            (
                "SELECT LEAD(value, 1) OVER (PARTITION BY region ORDER BY value) FROM t",
                "LEAD",
            ),
            (
                "SELECT FIRST_VALUE(value) OVER (PARTITION BY region ORDER BY value) FROM t",
                "FIRST_VALUE",
            ),
            (
                "SELECT LAST_VALUE(value) OVER (PARTITION BY region ORDER BY value ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) FROM t",
                "LAST_VALUE",
            ),
            (
                "SELECT NTH_VALUE(value, 2) OVER (PARTITION BY region ORDER BY value ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) FROM t",
                "NTH_VALUE",
            ),
        ] {
            let plan = sql_to_logical_plan(sql)
                .expect("partitioned value window should lower through the window path");
            assert!(format!("{plan:?}").contains(marker));
        }
    }

    #[test]
    fn lowers_partitioned_row_number_and_rows_aggregate_windows() {
        for (sql, marker) in [
            (
                "SELECT ROW_NUMBER() OVER (PARTITION BY region ORDER BY value) FROM t",
                "ROW_NUMBER",
            ),
            (
                "SELECT SUM(value) OVER (PARTITION BY region ORDER BY value ROWS BETWEEN 2 PRECEDING AND CURRENT ROW) FROM t",
                "SUM",
            ),
        ] {
            let plan = sql_to_logical_plan(sql)
                .expect("partitioned window should lower through the window path");
            assert!(format!("{plan:?}").contains(marker));
        }
    }

    #[test]
    fn rejects_ambiguous_tsql_percentile_cont_shapes() {
        for sql in [
            "SELECT PERCENTILE_CONT(fraction) WITHIN GROUP (ORDER BY value) OVER () FROM t",
            "SELECT PERCENTILE_CONT(0.5) WITHIN GROUP (ORDER BY value, region) OVER () FROM t",
            "SELECT PERCENTILE_CONT(0.5) WITHIN GROUP (ORDER BY value) FROM t",
            "SELECT PERCENTILE_CONT(0.5) WITHIN GROUP (ORDER BY value) OVER (ORDER BY region) FROM t",
        ] {
            assert!(
                sql_to_logical_plan(sql).is_err(),
                "unsupported shape accepted: {sql}"
            );
        }
    }

    #[test]
    fn lowers_unstyled_tsql_convert_aliases() {
        let plan = sql_to_logical_plan(
            "SELECT CONVERT(BIGINT, value), TRY_CONVERT(DATE, value), TRY_CONVERT(DATETIMEOFFSET, value), CONVERT(DATETIMEOFFSET, value) FROM t",
        )
        .expect("unstyled CONVERT should lower through CAST");
        let rendered = format!("{plan:?}");
        assert!(rendered.contains("Cast"), "{rendered}");
        assert!(rendered.contains("TRY_CAST_DATE32"), "{rendered}");
        assert!(rendered.contains("TRY_CAST_TIMESTAMP_TZ"), "{rendered}");
        assert!(rendered.contains("CONVERT_TIMESTAMP_TZ"), "{rendered}");
    }

    #[test]
    fn lowers_bounded_tsql_sized_text_casts_without_dropping_length() {
        for (sql, marker) in [
            (
                "SELECT CAST(value AS VARCHAR(12)) FROM t",
                "KAVEON_CAST_TEXT_12_VARCHAR",
            ),
            (
                "SELECT TRY_CAST(value AS CHAR(4)) FROM t",
                "KAVEON_CAST_TEXT_4_CHAR",
            ),
            (
                "SELECT CONVERT(VARCHAR(8), value) FROM t",
                "KAVEON_CAST_TEXT_8_VARCHAR",
            ),
            (
                "SELECT TRY_CONVERT(CHAR(2), value) FROM t",
                "KAVEON_CAST_TEXT_2_CHAR",
            ),
            (
                "SELECT CAST(value AS NVARCHAR(12)) FROM t",
                "KAVEON_CAST_TEXT_12_VARCHAR",
            ),
            (
                "SELECT TRY_CONVERT(NVARCHAR(8), value) FROM t",
                "KAVEON_CAST_TEXT_8_VARCHAR",
            ),
        ] {
            let plan = sql_to_logical_plan(sql)
                .expect("sized text casts should lower through the bounded UTF-8 contract");
            assert!(format!("{plan:?}").contains(marker), "{sql}: {plan:?}");
        }

        let error = sql_to_logical_plan("SELECT CONVERT(VARCHAR(8), value, 101) FROM t")
            .expect_err("sized text CONVERT styles must remain explicit");
        assert!(
            error.to_string().contains("does not accept a style"),
            "{error}"
        );
    }

    #[test]
    fn lowers_unbounded_tsql_nvarchar_to_utf8_text() {
        for sql in [
            "SELECT CAST(value AS NVARCHAR) FROM t",
            "SELECT TRY_CONVERT(NVARCHAR, value) FROM t",
        ] {
            let plan = sql_to_logical_plan(sql)
                .expect("unbounded NVARCHAR should use the Engine UTF-8 text contract");
            let rendered = format!("{plan:?}");
            assert!(
                rendered.contains("data_type: Utf8") || rendered.contains("TRY_CAST_UTF8"),
                "{sql}: {rendered}"
            );
        }
    }

    #[test]
    fn lowers_tsql_date_convert_styles() {
        for (sql, expected) in [
            (
                "SELECT CONVERT(DATE, '12/31/2024', 101) FROM t",
                "2024-12-31",
            ),
            (
                "SELECT CONVERT(DATE, 'Dec 31 2024', 0) FROM t",
                "2024-12-31",
            ),
            (
                "SELECT TRY_CONVERT(DATE, '20241231', 112) FROM t",
                "2024-12-31",
            ),
            (
                "SELECT CONVERT(DATE, '2024-12-31 23:59:59', 120) FROM t",
                "2024-12-31",
            ),
            (
                "SELECT TRY_CONVERT(DATE, '2024-12-31T23:59:59.123', 126) FROM t",
                "2024-12-31",
            ),
            (
                "SELECT CONVERT(DATE, '2024-12-31 23:59:59', 20) FROM t",
                "2024-12-31",
            ),
            (
                "SELECT TRY_CONVERT(DATE, '2024-12-31 23:59:59.123', 21) FROM t",
                "2024-12-31",
            ),
            (
                "SELECT CONVERT(DATE, '2024.12.31', 102) FROM t",
                "2024-12-31",
            ),
            (
                "SELECT CONVERT(DATE, '31.12.2024', 104) FROM t",
                "2024-12-31",
            ),
            (
                "SELECT CONVERT(DATE, '31-12-2024', 105) FROM t",
                "2024-12-31",
            ),
            (
                "SELECT CONVERT(DATE, '12-31-2024', 110) FROM t",
                "2024-12-31",
            ),
            (
                "SELECT CONVERT(DATE, '2024/12/31', 111) FROM t",
                "2024-12-31",
            ),
            (
                "SELECT CONVERT(DATE, '31 Dec 2024', 106) FROM t",
                "2024-12-31",
            ),
            (
                "SELECT TRY_CONVERT(DATE, 'Dec 31, 2024', 107) FROM t",
                "2024-12-31",
            ),
            (
                "SELECT CONVERT(DATE, '31 Dec 2024 23:59:59:123', 113) FROM t",
                "2024-12-31",
            ),
        ] {
            let plan = sql_to_logical_plan(sql).expect("styled CONVERT should lower");
            assert!(format!("{plan:?}").contains(expected), "{plan:?}");
        }
        let plan = sql_to_logical_plan("SELECT TRY_CONVERT(DATE, value, 101) FROM t")
            .expect("runtime DATE style should lower through the typed function");
        assert!(format!("{plan:?}").contains("TRY_CONVERT_DATE_STYLE_101"));
        let plan = sql_to_logical_plan("SELECT TRY_CONVERT(DATETIME2, value, 126) FROM t")
            .expect("runtime timestamp style should lower through the typed function");
        assert!(format!("{plan:?}").contains("TRY_CONVERT_TIMESTAMP_STYLE_126"));
        let plan = sql_to_logical_plan("SELECT TRY_CONVERT(DATETIME2, value, 113) FROM t")
            .expect("style 113 runtime timestamp should lower through the typed function");
        assert!(format!("{plan:?}").contains("TRY_CONVERT_TIMESTAMP_STYLE_113"));
    }

    #[test]
    fn lowers_tsql_time_convert_styles() {
        for (sql, expected) in [
            ("SELECT CONVERT(TIME, '12:34:56', 8) FROM t", "12:34:56"),
            (
                "SELECT TRY_CONVERT(TIME, '12:34:56', 108) FROM t",
                "12:34:56",
            ),
            (
                "SELECT CONVERT(TIME, '12:34:56:789', 114) FROM t",
                "12:34:56.789",
            ),
        ] {
            let plan =
                sql_to_logical_plan(sql).expect("bounded TIME conversion styles should lower");
            let rendered = format!("{plan:?}");
            assert!(rendered.contains(expected), "{sql}: {rendered}");
        }
        for sql in [
            "SELECT CONVERT(TIME, '12:34:56', 101) FROM t",
            "SELECT CONVERT(TIME, '12:34:56.789', 114) FROM t",
        ] {
            assert!(
                sql_to_logical_plan(sql).is_err(),
                "unsupported TIME style must fail closed: {sql}"
            );
        }
    }

    #[test]
    fn lowers_styled_tsql_timestamp_literals() {
        let plan = sql_to_logical_plan(
            "SELECT CONVERT(DATETIME2, '2024-12-31T23:59:59.123', 126), TRY_CONVERT(DATETIME2, '12/31/2024', 101), CONVERT(DATETIME2, '31 Dec 2024 23:59:59:123', 113) FROM t",
        )
        .expect("styled timestamp literals should lower");
        let rendered = format!("{plan:?}");
        assert!(rendered.contains("2024-12-31 23:59:59.123"), "{rendered}");
        assert!(rendered.contains("2024-12-31 00:00:00"), "{rendered}");
        assert!(rendered.contains("2024-12-31 23:59:59.123"), "{rendered}");
        assert!(rendered.contains("TimestampMicros"), "{rendered}");
    }

    #[test]
    fn lowers_tsql_try_parse_numeric() {
        let plan = sql_to_logical_plan("SELECT TRY_PARSE(value AS BIGINT) FROM t")
            .expect("TRY_PARSE numeric should lower");
        assert!(format!("{plan:?}").contains("TRY_CAST_INT64"));
        let decimal = sql_to_logical_plan("SELECT TRY_PARSE(value AS DECIMAL(10,2)) FROM t")
            .expect("TRY_PARSE decimal should lower");
        assert!(format!("{decimal:?}").contains("TRY_CAST_DECIMAL_10_2"));
        assert!(
            sql_to_logical_plan("SELECT TRY_PARSE(value AS BIGINT USING 'en-US') FROM t").is_err()
        );
        let temporal = sql_to_logical_plan("SELECT TRY_PARSE(value AS DATE) FROM t")
            .expect("invariant TRY_PARSE date should lower");
        assert!(format!("{temporal:?}").contains("TRY_CAST_DATE32"));
        let timestamp = sql_to_logical_plan("SELECT TRY_PARSE(value AS DATETIME2) FROM t")
            .expect("invariant TRY_PARSE DATETIME2 should lower");
        assert!(format!("{timestamp:?}").contains("TRY_CAST_TIMESTAMP"));
        let offset = sql_to_logical_plan("SELECT TRY_PARSE(value AS DATETIMEOFFSET) FROM t")
            .expect("invariant TRY_PARSE DATETIMEOFFSET should lower");
        assert!(format!("{offset:?}").contains("TRY_CAST_TIMESTAMP_TZ"));
        let time = sql_to_logical_plan("SELECT TRY_PARSE(value AS TIME) FROM t")
            .expect("invariant TRY_PARSE TIME should lower");
        assert!(format!("{time:?}").contains("TRY_CAST_TIME"));
        let datetime = sql_to_logical_plan("SELECT TRY_PARSE(value AS DATETIME) FROM t")
            .expect("invariant TRY_PARSE DATETIME should lower");
        assert!(format!("{datetime:?}").contains("TRY_CAST_TIMESTAMP"));
        let smalldatetime = sql_to_logical_plan("SELECT TRY_PARSE(value AS SMALLDATETIME) FROM t")
            .expect("invariant TRY_PARSE SMALLDATETIME should lower");
        assert!(format!("{smalldatetime:?}").contains("TRY_CAST_TIMESTAMP"));
        let try_cast_offset =
            sql_to_logical_plan("SELECT TRY_CAST(value AS DATETIMEOFFSET) FROM t")
                .expect("TRY_CAST DATETIMEOFFSET should lower");
        assert!(format!("{try_cast_offset:?}").contains("TRY_CAST_TIMESTAMP_TZ"));
    }

    #[test]
    fn lowers_tsql_parse_to_strict_invariant_casts() {
        let numeric = sql_to_logical_plan("SELECT PARSE(value AS BIGINT) FROM t")
            .expect("PARSE numeric should lower");
        assert!(format!("{numeric:?}").contains("Cast"));
        let date = sql_to_logical_plan("SELECT PARSE(value AS DATE) FROM t")
            .expect("PARSE date should lower");
        assert!(format!("{date:?}").contains("Date32"));
        let timestamp = sql_to_logical_plan("SELECT PARSE(value AS DATETIME2) FROM t")
            .expect("PARSE DATETIME2 should lower");
        assert!(format!("{timestamp:?}").contains("TimestampMicros"));
        assert!(sql_to_logical_plan("SELECT PARSE(value AS BIGINT USING 'en-US') FROM t").is_err());
    }

    #[test]
    fn lowers_tsql_square_to_power() {
        let plan = sql_to_logical_plan("SELECT SQUARE(actions) FROM t")
            .expect("SQUARE should lower through POWER");
        let rendered = format!("{plan:?}");
        assert!(rendered.contains("POWER"), "{rendered}");
    }

    #[test]
    fn lowers_tsql_ceil_and_floor_to_numeric_functions() {
        for (sql, function) in [
            (
                "SELECT CEILING(CAST(actions AS DOUBLE) / 3) FROM t",
                "CEILING",
            ),
            ("SELECT FLOOR(CAST(actions AS DOUBLE) / 3) FROM t", "FLOOR"),
        ] {
            let plan = sql_to_logical_plan(sql).expect("numeric ceil/floor should lower");
            let rendered = format!("{plan:?}");
            assert!(rendered.contains(function), "{rendered}");
        }
        let error = sql_to_logical_plan("SELECT FLOOR(event_date TO DAY) FROM t")
            .expect_err("datetime floor must remain outside numeric contract");
        assert!(error.to_string().contains("datetime units"), "{error}");
    }

    #[test]
    fn lowers_position_with_haystack_before_needle() {
        let plan = sql_to_logical_plan("SELECT POSITION('a' IN country) FROM t")
            .expect("POSITION should lower through the scalar evaluator");
        let rendered = format!("{plan:?}");
        assert!(rendered.contains("POSITION"), "{rendered}");
        assert!(rendered.contains("country"), "{rendered}");
    }

    #[test]
    fn versioned_tsql_corpus_matches_declared_boundaries() {
        let corpus: serde_json::Value = serde_json::from_str(include_str!(
            "../../../qualification/fixtures/tsql-read-compatibility-corpus-2026-10-28.json"
        ))
        .expect("T-SQL compatibility corpus must be valid JSON");
        let cases = corpus["cases"].as_array().expect("corpus cases");
        // The authoritative count and engine pin are checked by
        // `scripts/validate-tsql-compatibility-tracker.py`; this planner test
        // intentionally validates every declared boundary without duplicating
        // a fast-changing corpus count here.
        assert!(
            !cases.is_empty(),
            "T-SQL compatibility corpus must not be empty"
        );
        for case in cases {
            let sql = case["sql"].as_str().expect("corpus SQL");
            let status = case["status"].as_str().expect("corpus status");
            let result = sql_to_logical_plan(sql);
            match status {
                "planner_qualified" => {
                    assert!(
                        result.is_ok(),
                        "expected planner acceptance for {sql}: {result:?}"
                    );
                }
                "explicit_rejection" => {
                    assert!(result.is_err(), "expected explicit rejection for {sql}");
                }
                other => panic!("unknown T-SQL corpus status: {other}"),
            }
        }
    }

    #[test]
    fn tsql_order_by_all_expands_in_projection_order_and_keeps_null_lowest() {
        for (sql, direction, nulls_first) in [
            (
                "SELECT country, actions FROM t ORDER BY ALL",
                "true",
                "true",
            ),
            (
                "SELECT country, actions FROM t ORDER BY ALL DESC",
                "false",
                "false",
            ),
        ] {
            let plan = sql_to_logical_plan(sql).expect("ORDER BY ALL should lower");
            let rendered = format!("{plan:?}");
            assert!(
                rendered.contains(&format!("Column(\"country\"), {direction}, {nulls_first}")),
                "{rendered}"
            );
            assert!(
                rendered.contains(&format!("Column(\"actions\"), {direction}, {nulls_first}")),
                "{rendered}"
            );
            assert!(
                rendered.find("Column(\"country\")").unwrap()
                    < rendered.find("Column(\"actions\")").unwrap(),
                "keys must follow projection order: {rendered}"
            );
        }
    }

    #[test]
    fn tsql_order_by_all_rejects_wildcards_and_mixed_order_keys() {
        for sql in [
            "SELECT * FROM t ORDER BY ALL",
            "SELECT country FROM t ORDER BY ALL, actions",
            "SELECT country FROM t ORDER BY country, ALL",
            "SELECT country FROM t ORDER BY ALL NULLS FIRST",
        ] {
            let error = sql_to_logical_plan(sql)
                .expect_err("unsupported ORDER BY ALL shape must fail explicitly");
            assert!(error.to_string().contains("ORDER BY ALL"), "{error}");
        }
    }

    #[test]
    fn string_split_allows_default_alias_columns() {
        let plan = sql_to_logical_plan("SELECT value FROM STRING_SPLIT('a,b', ',') AS parts")
            .expect("STRING_SPLIT should provide its default value output");
        let rendered = format!("{plan:?}");
        assert!(rendered.contains("SPLIT"), "{rendered}");
    }

    #[test]
    fn tsql_string_split_rejects_invalid_literal_separator_width() {
        for sql in [
            "SELECT value FROM STRING_SPLIT('a,b', '') AS parts(value)",
            "SELECT value FROM STRING_SPLIT('a||b', '||') AS parts(value)",
        ] {
            let result = sql_to_logical_plan(sql);
            assert!(result.is_err(), "invalid T-SQL separator accepted: {sql}");
        }
        sql_to_logical_plan("SELECT value FROM STRING_SPLIT('aéb', 'é') AS parts(value)")
            .expect("a one-character Unicode separator is valid");
    }

    #[test]
    fn select_into_fails_closed_instead_of_becoming_a_read_only_select() {
        let result = sql_to_logical_plan("SELECT 1 AS id INTO created_table");
        let error = result.expect_err("SELECT INTO must not silently lose its write");
        assert!(error.to_string().contains("SELECT INTO is not supported"));
    }

    #[test]
    fn parses_window_frame_rows_between() {
        let plan = sql_to_logical_plan(
            "SELECT SUM(amount) OVER (ORDER BY id ROWS BETWEEN 2 PRECEDING AND CURRENT ROW) FROM t",
        )
        .unwrap();
        let LogicalPlan::Project { input, .. } = plan else {
            panic!("expected Project");
        };
        let LogicalPlan::Window { window_exprs, .. } = *input else {
            panic!("expected Window");
        };
        assert_eq!(window_exprs.len(), 1);
        let Expr::WindowFunction { frame, .. } = &window_exprs[0] else {
            panic!("expected WindowFunction");
        };
        let frame = frame.as_ref().expect("frame should be Some");
        assert_eq!(frame.units, WindowFrameUnits::Rows);
        assert_eq!(frame.start, WindowFrameBound::Preceding(2));
        assert_eq!(frame.end, WindowFrameBound::CurrentRow);
    }

    #[test]
    fn parses_temporal_range_interval_day_bounds() {
        let plan = sql_to_logical_plan(
            "SELECT SUM(v) OVER (ORDER BY d RANGE BETWEEN INTERVAL '2' DAY PRECEDING AND INTERVAL '1' DAY FOLLOWING) FROM t",
        )
        .unwrap();
        let LogicalPlan::Project { input, .. } = plan else {
            panic!("expected Project");
        };
        let LogicalPlan::Window { window_exprs, .. } = *input else {
            panic!("expected Window");
        };
        let Expr::WindowFunction { frame, .. } = &window_exprs[0] else {
            panic!("expected window expression");
        };
        let frame = frame.as_ref().expect("frame should be Some");
        assert_eq!(frame.start, WindowFrameBound::PrecedingDays(2));
        assert_eq!(frame.end, WindowFrameBound::FollowingDays(1));
    }

    #[test]
    fn parses_temporal_range_interval_second_bounds() {
        let plan = sql_to_logical_plan(
            "SELECT SUM(v) OVER (ORDER BY ts RANGE BETWEEN INTERVAL '2' SECOND PRECEDING AND INTERVAL '1' SECOND FOLLOWING) FROM t",
        )
        .unwrap();
        let LogicalPlan::Project { input, .. } = plan else {
            panic!("expected Project");
        };
        let LogicalPlan::Window { window_exprs, .. } = *input else {
            panic!("expected Window");
        };
        let Expr::WindowFunction { frame, .. } = &window_exprs[0] else {
            panic!("expected window expression");
        };
        let frame = frame.as_ref().expect("frame should be Some");
        assert_eq!(frame.start, WindowFrameBound::PrecedingSeconds(2));
        assert_eq!(frame.end, WindowFrameBound::FollowingSeconds(1));
    }

    #[test]
    fn parses_fractional_temporal_range_interval_second_bounds_as_nanos() {
        let plan = sql_to_logical_plan(
            "SELECT SUM(v) OVER (ORDER BY ts RANGE BETWEEN INTERVAL '1.250' SECOND PRECEDING AND INTERVAL '0.500' SECOND FOLLOWING) FROM t",
        )
        .unwrap();
        let LogicalPlan::Project { input, .. } = plan else {
            panic!("expected Project");
        };
        let LogicalPlan::Window { window_exprs, .. } = *input else {
            panic!("expected Window");
        };
        let Expr::WindowFunction { frame, .. } = &window_exprs[0] else {
            panic!("expected window expression");
        };
        let frame = frame.as_ref().expect("frame should be Some");
        assert_eq!(frame.start, WindowFrameBound::PrecedingNanos(1_250_000_000));
        assert_eq!(frame.end, WindowFrameBound::FollowingNanos(500_000_000));
    }

    #[test]
    fn parses_explicit_subsecond_temporal_range_units_as_nanos() {
        let plan = sql_to_logical_plan(
            "SELECT SUM(v) OVER (ORDER BY ts RANGE BETWEEN INTERVAL '1500' MILLISECOND PRECEDING AND INTERVAL '250000' MICROSECOND FOLLOWING) FROM t",
        )
        .unwrap();
        let LogicalPlan::Project { input, .. } = plan else {
            panic!("expected Project");
        };
        let LogicalPlan::Window { window_exprs, .. } = *input else {
            panic!("expected Window");
        };
        let Expr::WindowFunction { frame, .. } = &window_exprs[0] else {
            panic!("expected window expression");
        };
        let frame = frame.as_ref().expect("frame should be Some");
        assert_eq!(frame.start, WindowFrameBound::PrecedingNanos(1_500_000_000));
        assert_eq!(frame.end, WindowFrameBound::FollowingNanos(250_000_000));

        let plan = sql_to_logical_plan(
            "SELECT SUM(v) OVER (ORDER BY ts RANGE BETWEEN INTERVAL '250000000' NANOSECOND PRECEDING AND CURRENT ROW) FROM t",
        )
        .unwrap();
        let LogicalPlan::Project { input, .. } = plan else {
            panic!("expected Project");
        };
        let LogicalPlan::Window { window_exprs, .. } = *input else {
            panic!("expected Window");
        };
        let Expr::WindowFunction { frame, .. } = &window_exprs[0] else {
            panic!("expected window expression");
        };
        assert_eq!(
            frame.as_ref().expect("frame should be Some").start,
            WindowFrameBound::PrecedingNanos(250_000_000)
        );
    }

    #[test]
    fn parses_calendar_temporal_range_month_and_year_bounds() {
        let plan = sql_to_logical_plan(
            "SELECT SUM(v) OVER (ORDER BY d RANGE BETWEEN INTERVAL '1' MONTH PRECEDING AND INTERVAL '2' YEAR FOLLOWING) FROM t",
        )
        .unwrap();
        let LogicalPlan::Project { input, .. } = plan else {
            panic!("expected Project");
        };
        let LogicalPlan::Window { window_exprs, .. } = *input else {
            panic!("expected Window");
        };
        let Expr::WindowFunction { frame, .. } = &window_exprs[0] else {
            panic!("expected window expression");
        };
        let frame = frame.as_ref().expect("frame should be Some");
        assert_eq!(frame.start, WindowFrameBound::PrecedingMonths(1));
        assert_eq!(frame.end, WindowFrameBound::FollowingMonths(24));
    }

    #[test]
    fn parses_window_frame_unbounded() {
        let plan = sql_to_logical_plan(
            "SELECT SUM(x) OVER (PARTITION BY g ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) FROM t",
        )
        .unwrap();
        let LogicalPlan::Project { input, .. } = plan else {
            panic!("expected Project");
        };
        let LogicalPlan::Window { window_exprs, .. } = *input else {
            panic!("expected Window");
        };
        let Expr::WindowFunction { frame, .. } = &window_exprs[0] else {
            panic!("expected WindowFunction");
        };
        let frame = frame.as_ref().expect("frame should be Some");
        assert_eq!(frame.start, WindowFrameBound::UnboundedPreceding);
        assert_eq!(frame.end, WindowFrameBound::UnboundedFollowing);
    }

    #[test]
    fn lowers_window_ignore_nulls_for_value_functions() {
        let plan = sql_to_logical_plan(
            "SELECT FIRST_VALUE(value) IGNORE NULLS OVER (ORDER BY id) FROM events",
        )
        .unwrap();
        let LogicalPlan::Project { input, .. } = plan else {
            panic!("expected Project");
        };
        let LogicalPlan::Window { window_exprs, .. } = *input else {
            panic!("expected Window");
        };
        assert!(matches!(
            window_exprs.as_slice(),
            [Expr::WindowFunction { name, .. }] if name == "FIRST_VALUE_IGNORE_NULLS"
        ));
    }

    #[test]
    fn parses_decimal_literal() {
        let plan = sql_to_logical_plan("SELECT 123.45 FROM t").unwrap();
        let LogicalPlan::Project { columns, .. } = plan else {
            panic!("expected Project");
        };
        match &columns[0] {
            Expr::Literal(ScalarValue::Decimal128 {
                value,
                precision,
                scale,
            }) => {
                assert_eq!(*value, 12345);
                assert_eq!(*scale, 2);
                assert!(*precision >= 5);
            }
            other => panic!("expected Decimal128 literal, got {other:?}"),
        }
    }

    #[test]
    fn preserves_wide_integer_literal_exactly_for_uint64_cast() {
        let plan =
            sql_to_logical_plan("SELECT CAST(18446744073709551615 AS UINT64) FROM t").unwrap();
        let LogicalPlan::Project { columns, .. } = plan else {
            panic!("expected Project");
        };
        let Expr::Cast { expr, data_type } = &columns[0] else {
            panic!("expected UINT64 cast, got {:?}", columns[0]);
        };
        assert_eq!(data_type, &CastTarget::UInt64);
        assert!(matches!(
            expr.as_ref(),
            Expr::Literal(ScalarValue::Decimal128 {
                value: 18_446_744_073_709_551_615,
                precision: 20,
                scale: 0,
            })
        ));
    }

    #[test]
    fn expands_direct_and_chained_named_windows() {
        let plan = sql_to_logical_plan(
            "SELECT SUM(amount) OVER ordered, ROW_NUMBER() OVER partitioned FROM t WINDOW base AS (PARTITION BY region), partitioned AS (base), ordered AS (ORDER BY id ROWS BETWEEN 1 PRECEDING AND CURRENT ROW)",
        )
        .unwrap();
        let debug = format!("{plan:?}");
        assert!(
            debug.contains("partition_by: [Column(\"region\")]"),
            "{debug}"
        );
        assert!(
            debug.contains("order_by: [(Column(\"id\"), true, false)]"),
            "{debug}"
        );
        assert!(debug.contains("Rows"), "{debug}");
    }

    #[test]
    fn expands_named_window_over_values_source() {
        let plan = sql_to_logical_plan(
            "SELECT x, SUM(x) OVER w FROM (VALUES (1),(2)) t(x) WINDOW w AS (ORDER BY x ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW)",
        )
        .unwrap();
        let debug = format!("{plan:?}");
        assert!(debug.contains("WindowFunction"), "{debug}");
        assert!(debug.contains("Column(\"x\")"), "{debug}");
        assert!(debug.contains("UnboundedPreceding"), "{debug}");
    }

    #[test]
    fn rejects_unknown_and_cyclic_named_windows() {
        let unknown = sql_to_logical_plan(
            "SELECT ROW_NUMBER() OVER missing FROM t WINDOW declared AS (ORDER BY id)",
        )
        .unwrap_err();
        assert!(
            unknown
                .to_string()
                .contains("unknown named window 'missing'")
        );

        let cyclic = sql_to_logical_plan(
            "SELECT ROW_NUMBER() OVER first_window FROM t WINDOW first_window AS (second_window), second_window AS (first_window)",
        )
        .unwrap_err();
        assert!(
            cyclic
                .to_string()
                .contains("cyclic named window reference involving 'first_window'")
        );
    }

    #[test]
    fn parses_cast_to_decimal() {
        let plan = sql_to_logical_plan("SELECT CAST(x AS DECIMAL(10,2)) FROM t").unwrap();
        let LogicalPlan::Project { columns, .. } = plan else {
            panic!("expected Project");
        };
        assert!(matches!(
            columns[0],
            Expr::Cast {
                data_type: CastTarget::Decimal128 {
                    precision: 10,
                    scale: 2,
                },
                ..
            }
        ));
    }

    #[test]
    fn lowers_tsql_convert_to_decimal() {
        let plan = sql_to_logical_plan(
            "SELECT CONVERT(DECIMAL(10,2), CASE WHEN actions % 2 = 0 THEN CAST(actions AS VARCHAR) ELSE '0' END) FROM t",
        )
        .expect("strict decimal CONVERT should lower");
        let rendered = format!("{plan:?}");
        assert!(rendered.contains("Decimal128"), "{rendered}");
    }

    #[test]
    fn parses_numeric_array_literal_as_an_expression() {
        let plan = sql_to_logical_plan("SELECT ARRAY[1, 2.5] FROM t").unwrap();
        let LogicalPlan::Project { columns, .. } = plan else {
            panic!("expected Project");
        };
        assert!(matches!(
            &columns[0],
            Expr::Function { name, args }
                if name == "ARRAY" && args.len() == 2
        ));
    }

    #[test]
    fn lowers_array_sort_comparator_as_a_serializable_lambda_expression() {
        let plan = sql_to_logical_plan(
            "SELECT ARRAY_SORT(ARRAY[3, 1, 2], (x, y) -> CASE WHEN x < y THEN -1 WHEN x > y THEN 1 ELSE 0 END) FROM t",
        )
        .unwrap();
        let LogicalPlan::Project { columns, .. } = plan else {
            panic!("expected Project");
        };
        let Expr::Function { name, args } = &columns[0] else {
            panic!("expected ARRAY_SORT");
        };
        assert_eq!(name, "ARRAY_SORT");
        assert!(matches!(
            args.get(1),
            Some(Expr::Function { name, args })
                if name == "__KAVEON_LAMBDA" && args.len() == 3
        ));
    }

    #[test]
    fn lowers_zip_with_lambda_as_a_serializable_expression() {
        let plan =
            sql_to_logical_plan("SELECT ZIP_WITH(ARRAY[1, 2], ARRAY[10], (x, y) -> x + y) FROM t")
                .unwrap();
        let LogicalPlan::Project { columns, .. } = plan else {
            panic!("expected Project");
        };
        let Expr::Function { name, args } = &columns[0] else {
            panic!("expected ZIP_WITH");
        };
        assert_eq!(name, "ZIP_WITH");
        assert!(matches!(
            args.get(2),
            Some(Expr::Function { name, args })
                if name == "__KAVEON_LAMBDA" && args.len() == 3
        ));
    }

    #[test]
    fn lowers_filter_lambda_with_one_parameter() {
        let plan = sql_to_logical_plan("SELECT FILTER(ARRAY[1, 2, 3], x -> x > 1) FROM t").unwrap();
        let LogicalPlan::Project { columns, .. } = plan else {
            panic!("expected Project");
        };
        let Expr::Function { name, args } = &columns[0] else {
            panic!("expected FILTER");
        };
        assert_eq!(name, "FILTER");
        assert!(matches!(
            args.get(1),
            Some(Expr::Function { name, args })
                if name == "__KAVEON_LAMBDA" && args.len() == 2
        ));
    }

    #[test]
    fn lowers_transform_lambda_with_one_parameter() {
        let plan = sql_to_logical_plan("SELECT TRANSFORM(ARRAY[1, 2], x -> x + 1) FROM t").unwrap();
        let LogicalPlan::Project { columns, .. } = plan else {
            panic!("expected Project");
        };
        let Expr::Function { name, args } = &columns[0] else {
            panic!("expected TRANSFORM");
        };
        assert_eq!(name, "TRANSFORM");
        assert!(matches!(
            args.get(1),
            Some(Expr::Function { name, args })
                if name == "__KAVEON_LAMBDA" && args.len() == 2
        ));
    }

    #[test]
    fn lowers_array_match_lambdas() {
        for function in ["ALL_MATCH", "ANY_MATCH", "NONE_MATCH"] {
            let sql = format!("SELECT {function}(ARRAY[1, 2], x -> x > 0) FROM t");
            let plan = sql_to_logical_plan(&sql).unwrap();
            let LogicalPlan::Project { columns, .. } = plan else {
                panic!("expected Project");
            };
            let Expr::Function { name, args } = &columns[0] else {
                panic!("expected array predicate");
            };
            assert_eq!(name, function);
            assert!(matches!(
                args.get(1),
                Some(Expr::Function { name, args })
                    if name == "__KAVEON_LAMBDA" && args.len() == 2
            ));
        }
    }

    #[test]
    fn lowers_reduce_input_and_output_lambdas() {
        let plan = sql_to_logical_plan(
            "SELECT REDUCE(ARRAY[1, 2], 0, (state, value) -> state + value, state -> state * 2) FROM t",
        )
        .unwrap();
        let LogicalPlan::Project { columns, .. } = plan else {
            panic!("expected Project");
        };
        let Expr::Function { name, args } = &columns[0] else {
            panic!("expected REDUCE");
        };
        assert_eq!(name, "REDUCE");
        assert!(matches!(
            args.get(2),
            Some(Expr::Function { name, args })
                if name == "__KAVEON_LAMBDA" && args.len() == 3
        ));
        assert!(matches!(
            args.get(3),
            Some(Expr::Function { name, args })
                if name == "__KAVEON_LAMBDA" && args.len() == 2
        ));
    }

    #[test]
    fn lowers_map_filter_lambda() {
        let plan = sql_to_logical_plan(
            "SELECT MAP_FILTER(MAP(ARRAY['a', 'b'], ARRAY[1, 2]), (key, value) -> value > 1) FROM t",
        )
        .unwrap();
        let LogicalPlan::Project { columns, .. } = plan else {
            panic!("expected Project");
        };
        let Expr::Function { name, args } = &columns[0] else {
            panic!("expected MAP_FILTER");
        };
        assert_eq!(name, "MAP_FILTER");
        assert!(matches!(
            args.get(1),
            Some(Expr::Function { name, args })
                if name == "__KAVEON_LAMBDA" && args.len() == 3
        ));
    }

    #[test]
    fn lowers_transform_values_lambda() {
        let plan = sql_to_logical_plan(
            "SELECT TRANSFORM_VALUES(MAP(ARRAY['a'], ARRAY[1]), (key, value) -> value + 1) FROM t",
        )
        .unwrap();
        let LogicalPlan::Project { columns, .. } = plan else {
            panic!("expected Project");
        };
        let Expr::Function { name, args } = &columns[0] else {
            panic!("expected TRANSFORM_VALUES");
        };
        assert_eq!(name, "TRANSFORM_VALUES");
        assert!(matches!(
            args.get(1),
            Some(Expr::Function { name, args })
                if name == "__KAVEON_LAMBDA" && args.len() == 3
        ));
    }

    #[test]
    fn lowers_transform_keys_lambda() {
        let plan = sql_to_logical_plan(
            "SELECT TRANSFORM_KEYS(MAP(ARRAY['a'], ARRAY[1]), (key, value) -> CONCAT(key, '_x')) FROM t",
        )
        .unwrap();
        let LogicalPlan::Project { columns, .. } = plan else {
            panic!("expected Project");
        };
        let Expr::Function { name, args } = &columns[0] else {
            panic!("expected TRANSFORM_KEYS");
        };
        assert_eq!(name, "TRANSFORM_KEYS");
        assert!(matches!(
            args.get(1),
            Some(Expr::Function { name, args })
                if name == "__KAVEON_LAMBDA" && args.len() == 3
        ));
    }

    #[test]
    fn lowers_map_zip_with_three_parameter_lambda() {
        let plan = sql_to_logical_plan(
            "SELECT MAP_ZIP_WITH(MAP(ARRAY['a'], ARRAY[1]), MAP(ARRAY['a'], ARRAY[2]), (key, left_value, right_value) -> left_value + right_value) FROM t",
        )
        .unwrap();
        let LogicalPlan::Project { columns, .. } = plan else {
            panic!("expected Project");
        };
        let Expr::Function { name, args } = &columns[0] else {
            panic!("expected MAP_ZIP_WITH");
        };
        assert_eq!(name, "MAP_ZIP_WITH");
        assert!(matches!(
            args.get(2),
            Some(Expr::Function { name, args })
                if name == "__KAVEON_LAMBDA" && args.len() == 4
        ));
    }

    #[test]
    fn parses_cardinality_over_an_array_literal() {
        let plan = sql_to_logical_plan("SELECT CARDINALITY(ARRAY[1, 2.5]) FROM t").unwrap();
        let LogicalPlan::Project { columns, .. } = plan else {
            panic!("projection");
        };
        assert!(matches!(
            &columns[0],
            Expr::Function { name, args }
                if name == "CARDINALITY"
                    && matches!(&args[0], Expr::Function { name, args } if name == "ARRAY" && args.len() == 2)
        ));
    }

    #[test]
    fn parses_contains_over_an_array_literal() {
        let plan = sql_to_logical_plan("SELECT contains(ARRAY[1, 2], 2) FROM t").unwrap();
        let LogicalPlan::Project { columns, .. } = plan else {
            panic!("projection");
        };
        assert!(matches!(
            &columns[0],
            Expr::Function { name, args }
                if name == "CONTAINS"
                    && matches!(&args[0], Expr::Function { name, args } if name == "ARRAY" && args.len() == 2)
        ));
    }

    #[test]
    fn parses_contains_sequence_over_array_literals() {
        let plan =
            sql_to_logical_plan("SELECT CONTAINS_SEQUENCE(ARRAY[1, 2, 3], ARRAY[2, 3]) FROM t")
                .unwrap();
        let LogicalPlan::Project { columns, .. } = plan else {
            panic!("projection");
        };
        assert!(matches!(
            &columns[0],
            Expr::Function { name, args }
                if name == "CONTAINS_SEQUENCE"
                    && args.len() == 2
                    && matches!(&args[0], Expr::Function { name, .. } if name == "ARRAY")
                    && matches!(&args[1], Expr::Function { name, .. } if name == "ARRAY")
        ));
    }

    #[test]
    fn lowers_in_unnest_to_nullable_contains() {
        let plan = sql_to_logical_plan("SELECT 2 IN UNNEST(ARRAY[1, 2]) FROM t").unwrap();
        let LogicalPlan::Project { columns, .. } = plan else {
            panic!("projection");
        };
        assert!(matches!(
            &columns[0],
            Expr::Function { name, args }
                if name == "CONTAINS"
                    && args.len() == 2
                    && matches!(&args[0], Expr::Function { name, .. } if name == "ARRAY")
        ));

        let negated = sql_to_logical_plan("SELECT 3 NOT IN UNNEST(ARRAY[1, 2]) FROM t").unwrap();
        let LogicalPlan::Project { columns, .. } = negated else {
            panic!("projection");
        };
        assert!(matches!(&columns[0], Expr::Not(inner) if matches!(
            inner.as_ref(),
            Expr::Function { name, .. } if name == "CONTAINS"
        )));
    }

    #[test]
    fn rejects_row_producing_unnest_with_an_actionable_diagnostic() {
        for (sql, expected) in [
            ("SELECT * FROM UNNEST(1, 2)", "requires an ARRAY expression"),
            (
                "SELECT * FROM UNNEST(values) AS t(value)",
                "correlated UNNEST requires CROSS JOIN LATERAL",
            ),
        ] {
            let error = sql_to_logical_plan(sql).unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
        }
    }

    #[test]
    fn lowers_supported_quantified_array_comparisons() {
        for (sql, negated) in [
            ("SELECT 2 = ANY(ARRAY[1, 2]) FROM t", false),
            ("SELECT 3 <> ALL(ARRAY[1, 2]) FROM t", true),
        ] {
            let plan = sql_to_logical_plan(sql).unwrap();
            let LogicalPlan::Project { columns, .. } = plan else {
                panic!("projection");
            };
            let expression = if negated {
                match &columns[0] {
                    Expr::Not(inner) => inner.as_ref(),
                    other => panic!("expected NOT, got {other:?}"),
                }
            } else {
                &columns[0]
            };
            assert!(matches!(expression, Expr::Function { name, .. } if name == "CONTAINS"));
        }
        for (sql, expected) in [
            ("SELECT 2 > ANY(ARRAY[1, 2]) FROM t", "ARRAY_ANY_GT"),
            ("SELECT 2 <= ANY(ARRAY[1, 2]) FROM t", "ARRAY_ANY_LE"),
            ("SELECT 2 < ALL(ARRAY[1, 2]) FROM t", "ARRAY_ALL_LT"),
            ("SELECT 2 >= ALL(ARRAY[1, 2]) FROM t", "ARRAY_ALL_GE"),
            ("SELECT 2 <> ANY(ARRAY[1, 2]) FROM t", "ARRAY_ANY_NE"),
        ] {
            let plan = sql_to_logical_plan(sql).unwrap();
            let LogicalPlan::Project { columns, .. } = plan else {
                panic!("projection");
            };
            assert!(matches!(&columns[0], Expr::Function { name, .. } if name == expected));
        }
    }

    #[test]
    fn parses_array_position_over_an_array_literal() {
        let plan =
            sql_to_logical_plan("SELECT array_position(ARRAY['red', 'blue'], 'blue') FROM t")
                .unwrap();
        let LogicalPlan::Project { columns, .. } = plan else {
            panic!("projection");
        };
        assert!(matches!(
            &columns[0],
            Expr::Function { name, args }
                if name == "ARRAY_POSITION"
                    && args.len() == 2
                    && matches!(&args[0], Expr::Function { name, args } if name == "ARRAY" && args.len() == 2)
        ));
    }

    #[test]
    fn map_constructor_is_retained_as_a_typed_expression() {
        let plan = sql_to_logical_plan("SELECT MAP(ARRAY['a'], ARRAY[1]) FROM t").unwrap();
        let debug = format!("{plan:?}");
        assert!(debug.contains("Function { name: \"MAP\""));
    }

    #[test]
    fn rejects_invalid_decimal_precision_and_scale() {
        for (sql, expected) in [
            (
                "SELECT CAST(x AS DECIMAL(39,2)) FROM t",
                "DECIMAL precision must be between 1 and 38",
            ),
            (
                "SELECT CAST(x AS DECIMAL(8,9)) FROM t",
                "DECIMAL scale must be between 0 and precision",
            ),
        ] {
            let error = sql_to_logical_plan(sql).unwrap_err();
            assert!(error.to_string().contains(expected), "{sql}: {error}");
        }
    }

    #[test]
    fn casts_json_as_utf8_for_json_functions() {
        let plan = sql_to_logical_plan("SELECT CAST(payload AS JSON) FROM events").unwrap();
        let debug = format!("{plan:?}");
        assert!(debug.contains("JSON_PARSE"), "{debug}");

        let plan = sql_to_logical_plan("SELECT TRY_CAST(payload AS JSONB) FROM events").unwrap();
        let debug = format!("{plan:?}");
        assert!(debug.contains("TRY_JSON_PARSE"), "{debug}");
    }

    #[test]
    fn top_bounds_the_query_rather_than_being_discarded() {
        // sqlparser parses TOP onto the Select and nothing read that field,
        // so this lowered to an unbounded scan: on a billion-row table the
        // query asked for a hundred rows and returned every row it could
        // write before the result quota stopped it.
        let plan = sql_to_logical_plan("SELECT TOP 100 * FROM events").unwrap();
        let LogicalPlan::Limit { count, .. } = &plan else {
            panic!("TOP did not bound the plan: {plan:?}");
        };
        assert_eq!(*count, 100);
    }

    #[test]
    fn top_bounds_the_ordered_result_not_the_scan() {
        // T-SQL takes the first n OF THE ORDERED result, so the limit sits
        // above the sort. Applied inside the select it would take an
        // arbitrary n and then order those.
        let plan = sql_to_logical_plan("SELECT TOP 3 * FROM events ORDER BY user_id").unwrap();
        let LogicalPlan::Limit { input, count } = &plan else {
            panic!("expected a bounded plan: {plan:?}");
        };
        assert_eq!(*count, 3);
        assert!(
            format!("{input:?}").contains("Sort"),
            "the sort must be under the limit: {input:?}"
        );
    }

    #[test]
    fn top_and_limit_together_are_refused() {
        // Two bounds on one query is a question with two answers.
        let error = sql_to_logical_plan("SELECT TOP 5 * FROM events LIMIT 10").unwrap_err();
        assert!(error.to_string().contains("TOP and LIMIT"), "{error}");
    }

    #[test]
    fn top_percent_and_top_with_ties_are_lowered() {
        let percent = sql_to_logical_plan("SELECT TOP 10 PERCENT * FROM events").unwrap();
        assert!(format!("{percent:?}").contains("CEIL"), "{percent:?}");
        let ties =
            sql_to_logical_plan("SELECT TOP 3 WITH TIES * FROM events ORDER BY user_id").unwrap();
        assert!(format!("{ties:?}").contains("RANK"), "{ties:?}");
        let error = sql_to_logical_plan("SELECT TOP 3 WITH TIES * FROM events").unwrap_err();
        assert!(error.to_string().contains("ORDER BY"), "{error}");
        let percent_ties =
            sql_to_logical_plan("SELECT TOP 10 PERCENT WITH TIES * FROM events ORDER BY user_id")
                .expect("TOP PERCENT WITH TIES should lower through rank");
        let percent_ties = format!("{percent_ties:?}");
        assert!(percent_ties.contains("name: \"RANK\""), "{percent_ties}");
        let percent_error =
            sql_to_logical_plan("SELECT TOP 10 PERCENT WITH TIES * FROM events").unwrap_err();
        assert!(
            percent_error.to_string().contains("ORDER BY"),
            "{percent_error}"
        );
    }

    #[test]
    fn binary_codecs_check_argument_counts() {
        for call in [
            "from_utf8()",
            "from_utf8(X'ff', 65, 66)",
            "from_big_endian_32(X'00', 1)",
            "to_big_endian_64()",
            "to_ieee754_32(1, 2)",
            "from_ieee754_64()",
        ] {
            let error = sql_to_logical_plan(&format!("SELECT {call}")).unwrap_err();
            assert!(error.to_string().contains("expects"), "{call}: {error}");
        }
    }

    #[test]
    fn lowers_hex_literals_to_binary_inputs_for_substr() {
        let LogicalPlan::Project { columns, .. } = sql_to_logical_plan(
            "SELECT substr(X'ff001122ee', 1), substr(from_hex('ff001122ee'), 1), \
                    substr(X'FF 00', 1, 1), substr(from_hex('FF00'), 1, 1)",
        )
        .unwrap() else {
            panic!("expected projection");
        };
        assert_eq!(columns[0], columns[1]);
        assert_eq!(columns[2], columns[3]);
    }

    #[test]
    fn parses_trino_typed_json_literal() {
        let plan = sql_to_logical_plan("SELECT JSON '{\"a\": 7}'").unwrap();
        let debug = format!("{plan:?}");
        assert!(debug.contains("Function { name: \"JSON_PARSE\""), "{debug}");
    }

    #[test]
    fn parses_trino_uuid_literal_with_canonical_value() {
        let plan = sql_to_logical_plan("SELECT UUID '123E4567-E89B-12D3-A456-426614174000' AS id")
            .unwrap();
        let debug = format!("{plan:?}");
        assert!(
            debug.contains("Function { name: \"UUID_LITERAL\""),
            "{debug}"
        );
        assert!(
            debug.contains("123e4567-e89b-12d3-a456-426614174000"),
            "{debug}"
        );
        assert!(sql_to_logical_plan("SELECT UUID 'not-a-uuid'").is_err());
    }

    #[test]
    fn parses_trino_ipaddress_literal_with_canonical_value() {
        let plan = sql_to_logical_plan("SELECT IPADDRESS '192.0.2.1' AS address").unwrap();
        let debug = format!("{plan:?}");
        assert!(
            debug.contains("Function { name: \"IPADDRESS_LITERAL\""),
            "{debug}"
        );
        assert!(debug.contains("192.0.2.1"), "{debug}");
    }

    #[test]
    fn qualifies_after_window_evaluation() {
        let plan = sql_to_logical_plan(
            "SELECT row_number() OVER (PARTITION BY region ORDER BY user_id) AS rn FROM events QUALIFY rn = 1",
        )
        .unwrap();
        let LogicalPlan::Project { input, .. } = plan else {
            panic!("expected final projection");
        };
        let LogicalPlan::Filter { input, .. } = *input else {
            panic!("expected QUALIFY filter");
        };
        assert!(matches!(*input, LogicalPlan::Window { .. }));
    }

    #[test]
    fn parses_in_subquery() {
        let plan = sql_to_logical_plan(
            "SELECT * FROM orders WHERE user_id IN (SELECT id FROM users WHERE active = true)",
        )
        .unwrap();
        assert!(matches!(plan, LogicalPlan::SemiJoin { .. }));
    }

    #[test]
    fn parses_not_in_subquery() {
        let plan =
            sql_to_logical_plan("SELECT * FROM orders WHERE user_id NOT IN (SELECT id FROM users)")
                .unwrap();
        assert!(matches!(plan, LogicalPlan::AntiJoin { .. }));
    }

    #[test]
    fn parses_exists_subquery() {
        let plan = sql_to_logical_plan(
            "SELECT * FROM orders WHERE EXISTS (SELECT NULL FROM users WHERE users.id = 1)",
        )
        .unwrap();
        assert!(matches!(plan, LogicalPlan::SemiJoin { .. }));
    }

    #[test]
    fn rejects_correlated_subqueries_instead_of_rebinding_outer_columns() {
        for sql in [
            "SELECT * FROM orders WHERE EXISTS (SELECT 1 FROM users WHERE users.id = orders.user_id)",
            "SELECT * FROM orders o WHERE o.id IN (SELECT u.id FROM users u WHERE u.id = o.id)",
            "SELECT * FROM orders o WHERE o.total > (SELECT avg(u.score) FROM users u WHERE u.id = o.id)",
            "SELECT (SELECT avg(u.score) FROM users u WHERE u.id = o.id) FROM orders o",
        ] {
            assert!(
                sql_to_logical_plan(sql)
                    .unwrap_err()
                    .to_string()
                    .contains("correlated")
            );
        }
    }

    #[test]
    fn correlated_scalar_subqueries_are_rejected_with_explicit_scope_diagnostic() {
        let sql = "SELECT o.id FROM orders o WHERE o.total > (SELECT AVG(u.score) FROM users u WHERE u.id = o.id)";
        let error = sql_to_logical_plan(sql).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("correlated subqueries are unsupported"),
            "unexpected diagnostic: {error}"
        );

        // The binder lowering entry point deliberately preserves the outer
        // reference in the subquery filter. This is only a lowering contract;
        // an Apply/lateral execution operator is still required before this
        // shape can be admitted to runtime execution.
        let binder_plan = sql_to_logical_plan_for_binder(sql).unwrap();
        let text = format!("{binder_plan:?}");
        assert!(text.contains("Column(\"o.id\")"), "correlation was lost");
        assert!(text.contains("Column(\"u.id\")"), "inner key was lost");
    }

    /// Lowered for the binder, the same statements keep the outer
    /// reference in the subquery's own filter for the binder to lift; the
    /// join carries no residual until the binder sets one.
    #[test]
    fn lowers_correlated_subqueries_for_the_binder_with_the_reference_in_place() {
        let plan = sql_to_logical_plan_for_binder(
            "SELECT user_id FROM orders WHERE EXISTS (SELECT 1 FROM users WHERE users.id = orders.user_id)",
        )
        .unwrap();
        let LogicalPlan::Project { input, .. } = plan else {
            panic!("projection")
        };
        let LogicalPlan::SemiJoin {
            right, residual, ..
        } = *input
        else {
            panic!("semi join")
        };
        assert!(residual.is_none());
        let LogicalPlan::Project { input, .. } = *right else {
            panic!("subquery projection")
        };
        let LogicalPlan::Filter { predicate, .. } = *input else {
            panic!("the subquery keeps its filter")
        };
        assert_eq!(
            predicate,
            Expr::BinaryOp {
                left: Box::new(Expr::Column("users.id".into())),
                op: BinaryOp::Eq,
                right: Box::new(Expr::Column("orders.user_id".into())),
            }
        );
        assert!(matches!(
            sql_to_logical_plan_for_binder(
                "SELECT * FROM orders o WHERE o.id IN (SELECT u.id FROM users u WHERE u.id = o.id)"
            ),
            Ok(LogicalPlan::SemiJoin { .. })
        ));
        assert!(matches!(
            sql_to_logical_plan_for_binder(
                "SELECT * FROM orders o WHERE o.total > (SELECT avg(u.score) FROM users u WHERE u.id = o.id)"
            ),
            Ok(LogicalPlan::Filter { .. })
        ));
    }

    #[test]
    fn lowers_distinct_window_aggregates() {
        let plan = sql_to_logical_plan("SELECT COUNT(DISTINCT x) OVER () FROM t").unwrap();
        let text = format!("{plan:?}");
        assert!(text.contains("COUNT_DISTINCT"), "{text}");
    }

    #[test]
    fn window_order_preserves_explicit_nulls_first() {
        let plan = sql_to_logical_plan("SELECT RANK() OVER (ORDER BY x NULLS FIRST) FROM t")
            .expect("window NULLS FIRST is supported");
        let text = format!("{plan:?}");
        assert!(text.contains("true"), "{text}");
    }

    #[test]
    fn parses_not_exists_subquery() {
        let plan =
            sql_to_logical_plan("SELECT * FROM orders WHERE NOT EXISTS (SELECT 1 FROM users)")
                .unwrap();
        assert!(matches!(plan, LogicalPlan::AntiJoin { .. }));
    }

    #[test]
    fn parses_sum_distinct() {
        let plan = sql_to_logical_plan("SELECT SUM(DISTINCT amount) FROM t").unwrap();
        let LogicalPlan::Project { input, .. } = plan else {
            panic!("expected project")
        };
        let LogicalPlan::Aggregate { aggregates, .. } = *input else {
            panic!("expected aggregate")
        };
        assert!(matches!(
            aggregates.as_slice(),
            [AggregateExpr::Sum { distinct: true, .. }]
        ));
    }

    #[test]
    fn parses_avg_distinct() {
        let plan = sql_to_logical_plan("SELECT AVG(DISTINCT score) FROM t").unwrap();
        let LogicalPlan::Project { input, .. } = plan else {
            panic!("expected project")
        };
        let LogicalPlan::Aggregate { aggregates, .. } = *input else {
            panic!("expected aggregate")
        };
        assert!(matches!(
            aggregates.as_slice(),
            [AggregateExpr::Avg { distinct: true, .. }]
        ));
    }

    #[test]
    fn parses_stddev_and_variance_aliases_with_sample_semantics() {
        let (_, aggregates) = aggregates_of(
            "SELECT STDDEV(x), STDDEV_SAMP(x), STDDEV_POP(x), VARIANCE(x), VAR_SAMP(x), VAR_POP(x) FROM t",
        );
        assert!(matches!(
            aggregates.as_slice(),
            [
                AggregateExpr::StddevSamp {
                    distinct: false,
                    ..
                },
                AggregateExpr::StddevSamp {
                    distinct: false,
                    ..
                },
                AggregateExpr::StddevPop {
                    distinct: false,
                    ..
                },
                AggregateExpr::VarianceSamp {
                    distinct: false,
                    ..
                },
                AggregateExpr::VarianceSamp {
                    distinct: false,
                    ..
                },
                AggregateExpr::VariancePop {
                    distinct: false,
                    ..
                }
            ]
        ));
    }

    #[test]
    fn parses_array_agg_order_key_direction_and_null_placement() {
        let (_, aggregates) = aggregates_of(
            "SELECT ARRAY_AGG(x ORDER BY y ASC NULLS FIRST) FROM (VALUES (1, 2)) t(x, y)",
        );
        assert!(matches!(
            aggregates.as_slice(),
            [AggregateExpr::ArrayAgg {
                expr: Expr::Column(value),
                order_by,
                ..
            }] if value == "x" && order_by == &vec![(Expr::Column("y".into()), true, true)]
        ));

        let (_, aggregates) =
            aggregates_of("SELECT ARRAY_AGG(x ORDER BY y DESC) FROM (VALUES (1, 2)) t(x, y)");
        assert!(matches!(
            aggregates.as_slice(),
            [AggregateExpr::ArrayAgg { order_by, .. }]
                if order_by == &vec![(Expr::Column("y".into()), false, true)]
        ));

        let (_, aggregates) = aggregates_of(
            "SELECT ARRAY_AGG(x ORDER BY y ASC NULLS FIRST, z DESC NULLS LAST) FROM (VALUES (1, 2, 3)) t(x, y, z)",
        );
        assert!(matches!(
            aggregates.as_slice(),
            [AggregateExpr::ArrayAgg { order_by, .. }]
                if order_by == &vec![
                    (Expr::Column("y".into()), true, true),
                    (Expr::Column("z".into()), false, false),
                ]
        ));
    }

    #[test]
    fn computed_array_agg_argument_keeps_multiple_order_keys_in_projected_input() {
        let sql = "SELECT ARRAY_AGG(CAST(x AS INTEGER) ORDER BY y ASC NULLS LAST, z DESC NULLS FIRST) FROM (VALUES (10, 2, 1)) t(x, y, z)";
        let plan = trino_logical_plan(sql, &[], &HashMap::new(), false).unwrap();
        let rendered = format!("{plan:?}");
        assert!(rendered.contains("__kaveon_order_0_0"), "{rendered}");
        assert!(rendered.contains("__kaveon_order_0_1"), "{rendered}");
        assert!(
            rendered.contains(
                "order_by: [(Column(\"__kaveon_order_0_0\"), true, false), (Column(\"__kaveon_order_0_1\"), false, true)]"
            ),
            "{rendered}"
        );
    }

    #[test]
    fn array_agg_distinct_is_preserved_and_requires_order_key_to_match_value() {
        let sql = "SELECT ARRAY_AGG(DISTINCT x ORDER BY x) FROM t";
        let plan = sql_to_logical_plan(sql).unwrap();
        let rendered = format!("{plan:?}");
        assert!(
            rendered.contains("ArrayAgg { expr: Column(\"x\"), distinct: true"),
            "{rendered}"
        );

        let invalid = "SELECT ARRAY_AGG(DISTINCT x ORDER BY y) FROM t";
        let error = sql_to_logical_plan(invalid).unwrap_err().to_string();
        assert!(
            error.contains("ORDER BY expressions must match"),
            "{invalid}: {error}"
        );
    }

    #[test]
    fn trino_dialect_collects_stddev_and_variance_as_aggregates() {
        let plan = trino_logical_plan(
            "SELECT STDDEV_POP(x), STDDEV_SAMP(x), VAR_POP(x), VAR_SAMP(x), STDDEV(x), VARIANCE(x) FROM (VALUES (1.0), (2.0), (3.0)) t(x)",
            &[],
            &HashMap::new(),
            false,
        )
        .expect("Trino variance aggregates should lower through the aggregate planner");
        let LogicalPlan::Project { input, .. } = plan else {
            panic!("expected projection over aggregate");
        };
        let LogicalPlan::Aggregate { aggregates, .. } = *input else {
            panic!("variance calls must not remain scalar expressions");
        };
        assert!(matches!(
            aggregates.as_slice(),
            [
                AggregateExpr::StddevPop {
                    distinct: false,
                    ..
                },
                AggregateExpr::StddevSamp {
                    distinct: false,
                    ..
                },
                AggregateExpr::VariancePop {
                    distinct: false,
                    ..
                },
                AggregateExpr::VarianceSamp {
                    distinct: false,
                    ..
                },
                AggregateExpr::StddevSamp {
                    distinct: false,
                    ..
                },
                AggregateExpr::VarianceSamp {
                    distinct: false,
                    ..
                }
            ]
        ));
    }

    #[test]
    fn parses_distinct_statistical_aggregates() {
        let (_, aggregates) =
            aggregates_of("SELECT STDDEV_SAMP(DISTINCT x), VAR_POP(DISTINCT x) FROM t");
        assert!(matches!(
            aggregates.as_slice(),
            [
                AggregateExpr::StddevSamp { distinct: true, .. },
                AggregateExpr::VariancePop { distinct: true, .. }
            ]
        ));
    }

    #[test]
    fn parses_distinct_extrema_as_regular_extrema() {
        for sql in [
            "SELECT MIN(DISTINCT amount) FROM t",
            "SELECT MAX(DISTINCT amount) FROM t",
        ] {
            sql_to_logical_plan(sql).expect("DISTINCT extrema are Trino-compatible");
        }
    }

    #[test]
    fn lowers_aggregate_filter_to_null_preserving_case() {
        let (_, aggregates) = aggregates_of(
            "SELECT COUNT(*) FILTER (WHERE active), SUM(amount) FILTER (WHERE amount > 0) FROM events",
        );
        assert_eq!(aggregates.len(), 2);
        let plan = sql_to_logical_plan(
            "SELECT COUNT(*) FILTER (WHERE active), SUM(amount) FILTER (WHERE amount > 0) FROM events",
        )
        .unwrap();
        assert!(format!("{plan:?}").contains("Case {"));
    }

    #[test]
    fn array_agg_filter_is_preserved_as_a_distinct_typed_predicate() {
        let sql = "SELECT ARRAY_AGG(v) AS all_values, ARRAY_AGG(v) FILTER (WHERE keep) AS kept_values FROM events";
        let (_, aggregates) = aggregates_of(sql);
        assert!(matches!(
            aggregates.as_slice(),
            [
                AggregateExpr::ArrayAgg { filter: None, .. },
                AggregateExpr::ArrayAgg {
                    filter: Some(Expr::Column(name)),
                    ..
                }
            ] if name == "__kaveon_filter_1"
        ));

        let plan = sql_to_logical_plan(sql).unwrap();
        let rendered = format!("{plan:?}");
        assert!(rendered.contains("__kaveon_filter_1"), "{rendered}");
        assert!(
            rendered.contains("__kaveon_aggregate_0_array_agg_v"),
            "{rendered}"
        );
        assert!(
            rendered.contains("__kaveon_aggregate_1_array_agg_v"),
            "{rendered}"
        );
        assert!(!rendered.contains("Case {"), "{rendered}");
    }

    #[test]
    fn filtered_array_agg_projection_identity_includes_order_keys() {
        let sql = "SELECT ARRAY_AGG(v ORDER BY a) FILTER (WHERE keep) AS by_a, ARRAY_AGG(v ORDER BY b) FILTER (WHERE keep) AS by_b FROM events";
        let plan = sql_to_logical_plan(sql).unwrap();
        let rendered = format!("{plan:?}");
        assert!(rendered.contains("__kaveon_order_0_0"), "{rendered}");
        assert!(rendered.contains("__kaveon_order_1_0"), "{rendered}");
        assert!(
            rendered.contains("output_alias: Some(\"__kaveon_aggregate_0_array_agg_v\")"),
            "{rendered}"
        );
        assert!(
            rendered.contains("output_alias: Some(\"__kaveon_aggregate_1_array_agg_v\")"),
            "{rendered}"
        );
        assert!(rendered.contains("name: \"by_a\""), "{rendered}");
        assert!(rendered.contains("name: \"by_b\""), "{rendered}");
    }

    #[test]
    fn array_agg_filter_rejects_unqualified_predicate_forms() {
        for predicate in [
            "name LIKE 'A%'",
            "LOWER(name) = 'a'",
            "CASE WHEN keep THEN true ELSE false END",
        ] {
            let sql = format!("SELECT ARRAY_AGG(v) FILTER (WHERE {predicate}) FROM events");
            let error = sql_to_logical_plan(&sql).unwrap_err().to_string();
            assert!(
                error.contains("ARRAY_AGG FILTER supports only"),
                "{sql}: {error}"
            );
        }
    }

    #[test]
    fn lowers_window_aggregate_filter_to_null_preserving_case() {
        let plan = sql_to_logical_plan(
            "SELECT SUM(amount) FILTER (WHERE amount > 0) OVER (PARTITION BY region) FROM events",
        )
        .unwrap();
        let debug = format!("{plan:?}");
        assert!(debug.contains("WindowFunction"), "{debug}");
        assert!(debug.contains("Case {"), "{debug}");
        assert!(!debug.contains("FILTER is unsupported"), "{debug}");
    }

    #[test]
    fn lowers_approximate_aggregate_filters_to_null_preserving_case() {
        let plan = sql_to_logical_plan(
            "SELECT APPROX_COUNT_DISTINCT(user_id) FILTER (WHERE active), \
                    APPROX_PERCENTILE(latency, 0.95) FILTER (WHERE status = 'ok') \
             FROM events",
        )
        .unwrap();
        let debug = format!("{plan:?}");
        assert!(debug.matches("Case {").count() >= 2, "{debug}");
        assert!(!debug.contains("FILTER is unsupported"), "{debug}");
    }

    #[test]
    fn preserves_approx_percentile_fraction_when_lowering_filter() {
        let (_columns, aggregates) = aggregates_of(
            "SELECT APPROX_PERCENTILE(latency, 0.95) FILTER (WHERE status = 'ok') FROM events",
        );
        let [aggregate] = aggregates.as_slice() else {
            panic!("expected one aggregate: {aggregates:?}");
        };
        assert!(matches!(
            aggregate,
            AggregateExpr::ApproxPercentile {
                expr: Expr::Column(column),
                percentiles: Percentiles { fractions, list: false }
            } if column == "__kaveon_arg_0" && fractions == &vec![0.95]
        ));
    }

    #[test]
    fn weighted_percentiles_project_the_value_and_weight_together() {
        let LogicalPlan::Project { columns, input } = sql_to_logical_plan(
            "SELECT APPROX_PERCENTILE(latency, n, 0.5), \
                    APPROX_PERCENTILE(latency, n, ARRAY[0, 0.9], 0.01) FILTER (WHERE active) \
             FROM events",
        )
        .unwrap() else {
            panic!("expected output projection");
        };
        let LogicalPlan::Aggregate {
            aggregates, input, ..
        } = *input
        else {
            panic!("expected aggregate");
        };
        let LogicalPlan::Project {
            columns: inputs, ..
        } = *input
        else {
            panic!("expected input projection");
        };
        assert_eq!(aggregates.len(), 2);
        for (index, aggregate) in aggregates.iter().enumerate() {
            assert_eq!(columns[index], Expr::Column(aggregate.output_name()));
            let Expr::Alias { expr, name } = &inputs[index] else {
                panic!("expected aliased input");
            };
            assert_eq!(aggregate.argument(), &Expr::Column(name.clone()));
            let Expr::Function { name, args } = expr.as_ref() else {
                panic!("expected weighted input");
            };
            assert_eq!(name, "__KAVEON_WEIGHTED_PERCENTILE");
            assert_eq!(args[1], Expr::Column("n".into()));
            if index == 0 {
                assert_eq!(args.len(), 2);
                assert_eq!(args[0], Expr::Column("latency".into()));
                assert_eq!(
                    aggregate.arguments()[1],
                    Expr::Literal(ScalarValue::Float64(0.5))
                );
            } else {
                assert!(matches!(args[0], Expr::Case { .. }));
                assert_eq!(args[2], Expr::Literal(ScalarValue::Float64(0.01)));
                assert!(matches!(
                    aggregate,
                    AggregateExpr::ApproxPercentile {
                        percentiles: Percentiles { fractions, list: true }, ..
                    } if fractions == &[0.0, 0.9]
                ));
            }
        }
    }

    #[test]
    fn keeps_column_statistics_filter_explicitly_unsupported() {
        let error = sql_to_logical_plan(
            "SELECT COLUMN_STATISTICS(value) FILTER (WHERE active) FROM events",
        )
        .unwrap_err()
        .to_string();
        assert_eq!(error, "sql: FILTER is unsupported for COLUMN_STATISTICS");
    }

    #[test]
    fn lowers_count_if_to_the_existing_filtered_count_state() {
        let (columns, aggregates) = aggregates_of(
            "SELECT region, COUNT_IF(actions > 5) AS active FROM events GROUP BY region",
        );
        assert!(matches!(
            aggregates.as_slice(),
            [AggregateExpr::Count {
                expr: Expr::Column(name),
                distinct: false
            }] if name == "__kaveon_arg_0"
        ));
        assert!(format!("{:?}", columns[1]).contains("count___kaveon_arg_0"));
        assert!(
            sql_to_logical_plan(
                "SELECT COUNT_IF(actions > 5) OVER (PARTITION BY region) FROM events"
            )
            .is_ok()
        );
        let filtered = sql_to_logical_plan(
            "SELECT COUNT_IF(actions > 5) FILTER (WHERE region = 'EU') FROM events",
        )
        .unwrap();
        assert!(format!("{filtered:?}").contains("And("));
    }

    #[test]
    fn lowers_trino_boolean_aggregate_names_and_filter() {
        let sql = "SELECT BOOL_AND(active), BOOL_OR(active) FILTER (WHERE region = 'EU'), EVERY(active) FROM events";
        let (_columns, aggregates) = aggregates_of(sql);
        assert!(matches!(
            aggregates.as_slice(),
            [
                AggregateExpr::BoolAnd(_),
                AggregateExpr::BoolOr(_),
                AggregateExpr::Every(_)
            ]
        ));
        let plan = sql_to_logical_plan(sql).unwrap();
        assert!(format!("{plan:?}").contains("Case {"));
        assert_eq!(aggregates[0].written_name(), "BOOL_AND");
        assert_eq!(aggregates[1].written_name(), "BOOL_OR");
        assert_eq!(aggregates[2].written_name(), "EVERY");
    }

    #[test]
    fn count_if_requires_one_predicate() {
        for sql in [
            "SELECT COUNT_IF() FROM events",
            "SELECT COUNT_IF(actions > 5, errors = 0) FROM events",
            "SELECT COUNT_IF(*) FROM events",
        ] {
            let error = sql_to_logical_plan(sql).unwrap_err().to_string();
            assert!(!error.is_empty(), "{sql}");
        }
    }

    fn aggregates_of(sql: &str) -> (Vec<Expr>, Vec<AggregateExpr>) {
        let plan = sql_to_logical_plan(sql).unwrap();
        let LogicalPlan::Project { input, columns } = plan else {
            panic!("expected Project");
        };
        let LogicalPlan::Aggregate { aggregates, .. } = *input else {
            panic!("expected Aggregate under Project");
        };
        (columns, aggregates)
    }

    #[test]
    fn parses_approximate_aggregates_and_names_their_outputs() {
        let (columns, aggregates) = aggregates_of(
            "SELECT APPROX_COUNT_DISTINCT(user_id), approx_distinct(country) AS c, \
             APPROX_PERCENTILE(latency, 0.5), APPROX_PERCENTILE(latency, ARRAY[0.9, 0.99]) \
             FROM events",
        );
        assert_eq!(
            aggregates,
            vec![
                AggregateExpr::ApproxDistinct {
                    expr: Expr::Column("user_id".into()),
                    as_count: false,
                    max_error: None,
                },
                AggregateExpr::ApproxDistinct {
                    expr: Expr::Column("country".into()),
                    as_count: false,
                    max_error: Some(DEFAULT_DISTINCT_ERROR),
                },
                AggregateExpr::ApproxPercentile {
                    expr: Expr::Column("latency".into()),
                    percentiles: Percentiles {
                        fractions: vec![0.5],
                        list: false
                    }
                },
                AggregateExpr::ApproxPercentile {
                    expr: Expr::Column("latency".into()),
                    percentiles: Percentiles {
                        fractions: vec![0.9, 0.99],
                        list: true
                    }
                },
            ]
        );
        assert!(aggregates.iter().all(AggregateExpr::is_approximate));
        // The projection carries the calls under their canonical names, so
        // the planners bind them to the same output columns the aggregate
        // names itself by.
        let names = aggregates
            .iter()
            .map(AggregateExpr::output_name)
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            [
                "approx_count_distinct_user_id",
                "approx_count_distinct_country, 0.023",
                "approx_percentile_latency, 0.5",
                "approx_percentile_latency, array[0.9, 0.99]",
            ]
        );
        for (column, aggregate) in columns.iter().zip(&aggregates) {
            let call = match column {
                Expr::Alias { expr, .. } => expr.as_ref(),
                other => other,
            };
            let Expr::Function { name, args } = call else {
                panic!("projection carries the call: {column:?}");
            };
            assert_eq!(
                kaveon_core::aggregate_output_name(name, args),
                aggregate.output_name()
            );
        }
    }

    #[test]
    fn parses_trino_approx_set_as_a_sketch_returning_aggregate() {
        let (columns, aggregates) =
            aggregates_of("SELECT APPROX_SET(x) AS sketch FROM (VALUES (1), (2), (2)) t(x)");
        assert!(matches!(
            aggregates.as_slice(),
            [AggregateExpr::ApproxSet(Expr::Column(name))] if name == "x"
        ));
        assert_eq!(aggregates[0].function_name(), "APPROX_SET");
        assert!(matches!(
            columns.as_slice(),
            [Expr::Alias { name, .. }] if name == "sketch"
        ));
    }

    #[test]
    fn approximate_aggregates_over_expressions_lower_like_exact_ones() {
        let (columns, aggregates) =
            aggregates_of("SELECT APPROX_PERCENTILE(latency * 2, 0.5) + 1 FROM events");
        assert!(matches!(
            &aggregates[0],
            AggregateExpr::ApproxPercentile { expr: Expr::Column(name), .. } if name == "__kaveon_arg_0"
        ));
        assert_eq!(
            columns[0],
            Expr::BinaryOp {
                left: Box::new(Expr::Column("approx_percentile___kaveon_arg_0, 0.5".into())),
                op: BinaryOp::Plus,
                right: Box::new(Expr::Literal(ScalarValue::Int64(1))),
            }
        );
    }

    #[test]
    fn approximate_aggregates_refuse_what_they_cannot_answer() {
        for (sql, message) in [
            (
                "SELECT APPROX_COUNT_DISTINCT(*) FROM events",
                "requires a column argument",
            ),
            (
                "SELECT APPROX_COUNT_DISTINCT(DISTINCT user_id) FROM events",
                "DISTINCT is not supported",
            ),
            (
                "SELECT APPROX_PERCENTILE(latency) FROM events",
                "one percentile",
            ),
            (
                "SELECT APPROX_PERCENTILE(latency, 1.5) FROM events",
                "not between 0 and 1",
            ),
            (
                "SELECT APPROX_PERCENTILE(latency, ARRAY[NULL]) FROM events",
                "cannot contain NULL",
            ),
            (
                "SELECT APPROX_PERCENTILE(latency, n, p, 0.01) FROM events",
                "numeric constants",
            ),
            (
                "SELECT APPROX_PERCENTILE(latency, n, 0.5, 0.01, 1) FROM events",
                "one percentile",
            ),
            (
                "SELECT APPROX_PERCENTILE(latency, p) FROM events",
                "numeric constants",
            ),
        ] {
            let error = sql_to_logical_plan(sql).unwrap_err().to_string();
            assert!(error.contains(message), "{sql}: {error}");
        }
    }

    #[test]
    fn count_big_distinct_lowers_to_exact_distinct_count() {
        let LogicalPlan::Project { input, .. } =
            sql_to_logical_plan("SELECT COUNT_BIG(DISTINCT user_id) FROM events").unwrap()
        else {
            panic!("expected project")
        };
        let LogicalPlan::Aggregate {
            aggregates, input, ..
        } = *input
        else {
            panic!("expected aggregate")
        };
        assert!(matches!(
            aggregates.as_slice(),
            [AggregateExpr::Count {
                expr: Expr::Column(name),
                distinct: false,
            }] if name == "user_id"
        ));
        assert!(matches!(*input, LogicalPlan::Distinct { .. }));
    }

    #[test]
    fn the_approximate_setting_turns_exact_distinct_counts_into_sketches() {
        let sql = "SELECT COUNT(DISTINCT user_id), COUNT(user_id), SUM(DISTINCT n) FROM events";
        let LogicalPlan::Project { input, .. } =
            sql_to_logical_plan_for_binder_approximate(sql).unwrap()
        else {
            panic!("expected Project");
        };
        let LogicalPlan::Aggregate {
            aggregates: approximated,
            ..
        } = *input
        else {
            panic!("expected Aggregate under Project");
        };
        // Without the setting the same statement keeps its exact count.
        assert!(matches!(
            aggregates_of(sql).1[0],
            AggregateExpr::Count { distinct: true, .. }
        ));
        // A lone COUNT(DISTINCT) is otherwise a DISTINCT stage; the
        // setting makes it a sketch instead.
        let LogicalPlan::Project { input, .. } = sql_to_logical_plan_for_binder_approximate(
            "SELECT COUNT(DISTINCT user_id) FROM events",
        )
        .unwrap() else {
            panic!("expected Project");
        };
        assert!(matches!(
            *input,
            LogicalPlan::Aggregate { ref aggregates, ref input, .. }
                if matches!(aggregates[0], AggregateExpr::ApproxDistinct { as_count: true, .. })
                    && matches!(**input, LogicalPlan::Scan { .. })
        ));
        assert_ne!(approximated[0].output_name(), approximated[1].output_name());
        assert!(matches!(
            approximated.as_slice(),
            [
                AggregateExpr::ApproxDistinct { as_count: true, .. },
                AggregateExpr::Count {
                    distinct: false,
                    ..
                },
                AggregateExpr::Sum { distinct: true, .. },
            ]
        ));
    }

    #[test]
    fn scalar_select_without_from_uses_one_implicit_row() {
        let plan = sql_to_logical_plan("SELECT CAST(1 AS BIGINT) AS value").unwrap();
        let LogicalPlan::Project { input, columns } = plan else {
            panic!("expected projection");
        };
        assert_eq!(columns.len(), 1);
        assert!(matches!(
            *input,
            LogicalPlan::Unnest { ref columns, .. } if columns == &["_kaveon_unit"]
        ));
    }

    #[test]
    fn scalar_select_set_operations_have_a_row_per_branch() {
        let plan = sql_to_logical_plan("SELECT 1 UNION ALL SELECT 2").unwrap();
        let LogicalPlan::Union { inputs, all } = plan else {
            panic!("expected union");
        };
        assert!(all);
        assert_eq!(inputs.len(), 2);
        assert!(inputs.iter().all(|input| matches!(
            input,
            LogicalPlan::Project { input, .. }
                if matches!(input.as_ref(), LogicalPlan::Unnest { .. })
        )));
    }

    #[test]
    fn bounded_linear_recursive_cte_lowers_to_sequence_unnest() {
        let plan = sql_to_logical_plan(
            "WITH RECURSIVE numbers(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM numbers WHERE n < 5) SELECT * FROM numbers",
        )
        .expect("bounded linear recursion should lower through SEQUENCE");
        let debug = format!("{plan:?}");
        assert!(debug.contains("name: \"SEQUENCE\""), "{debug}");
        assert!(debug.contains("Unnest"), "{debug}");
    }

    #[test]
    fn inferred_recursive_cte_column_lowers_to_sequence_unnest() {
        let plan = sql_to_logical_plan(
            "WITH RECURSIVE numbers AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM numbers WHERE n < 3) SELECT n FROM numbers ORDER BY n",
        )
        .expect("seed alias should infer a bounded recursive CTE column");
        let debug = format!("{plan:?}");
        assert!(debug.contains("name: \"SEQUENCE\""), "{debug}");
        assert!(debug.contains("Unnest"), "{debug}");
    }

    #[test]
    fn values_relation_lowers_to_columnar_unnest() {
        let plan = sql_to_logical_plan("VALUES (1, 'a'), (2, 'b')").unwrap();
        let LogicalPlan::Unnest {
            expressions,
            columns,
            with_ordinality,
            ..
        } = plan
        else {
            panic!("expected values unnest");
        };
        assert_eq!(columns, ["column1", "column2"]);
        assert!(!with_ordinality);
        assert_eq!(expressions.len(), 2);
        assert!(expressions.iter().all(|expr| matches!(
            expr,
            Expr::Function { name, args } if name == "ARRAY" && args.len() == 2
        )));
    }

    #[test]
    fn trino_nested_values_uses_integer_literals_while_native_values_remains_bigint() {
        let sql = "SELECT x FROM (VALUES (1)) AS t(x)";
        let trino = trino_logical_plan(sql, &[], &HashMap::new(), false).unwrap();
        let trino_debug = format!("{trino:?}");
        assert!(trino_debug.contains("data_type: Int32"), "{trino_debug}");

        let native = sql_to_logical_plan(sql).unwrap();
        let native_debug = format!("{native:?}");
        assert!(native_debug.contains("Int64(1)"), "{native_debug}");
        assert!(!native_debug.contains("data_type: Int32"), "{native_debug}");

        let wide = trino_logical_plan(
            "SELECT x FROM (VALUES (2147483648)) AS t(x)",
            &[],
            &HashMap::new(),
            false,
        )
        .unwrap();
        let wide_debug = format!("{wide:?}");
        assert!(wide_debug.contains("Int64(2147483648)"), "{wide_debug}");
    }

    #[test]
    fn derived_column_lists_bind_computed_outputs_by_position() {
        let plan = sql_to_logical_plan(
            "SELECT t.a, t.b FROM (SELECT CAST(7 AS BIGINT), 3 AS old_name) t(a,b)",
        )
        .unwrap();
        let LogicalPlan::Project { input, .. } = plan else {
            panic!("expected outer projection")
        };
        let LogicalPlan::Project { columns, .. } = *input else {
            panic!("expected derived projection")
        };
        assert!(
            matches!(&columns[..], [Expr::Alias { name: a, expr }, Expr::Alias { name: b, .. }]
            if a == "t.a" && b == "t.b" && matches!(expr.as_ref(), Expr::Cast { .. }))
        );
        let error = sql_to_logical_plan("SELECT x FROM (SELECT 1, 2) t(x)").unwrap_err();
        assert!(
            error
                .to_string()
                .contains("alias has 1 columns but the relation has 2")
        );
    }

    #[test]
    fn derived_values_honor_relation_column_aliases() {
        let plan = sql_to_logical_plan(
            "SELECT t.id, t.label FROM (VALUES (1, 'a'), (2, 'b')) AS t(id, label)",
        )
        .unwrap();
        let LogicalPlan::Project { input, .. } = plan else {
            panic!("expected projection");
        };
        assert!(matches!(
            input.as_ref(),
            LogicalPlan::Project { columns, .. }
                if columns == &vec![
                    Expr::Alias {
                        expr: Box::new(Expr::Column("id".to_owned())),
                        name: "t.id".to_owned(),
                    },
                    Expr::Alias {
                        expr: Box::new(Expr::Column("label".to_owned())),
                        name: "t.label".to_owned(),
                    },
                ]
        ));
    }

    #[test]
    fn bracketed_distinct_identifier_is_not_lowered_as_array() {
        let plan = sql_to_logical_plan("SELECT DISTINCT [year] FROM climate_energy.energy_annual")
            .expect("SQL Server bracketed identifiers should lower as columns");
        let debug = format!("{plan:?}");
        assert!(!debug.contains("name: \"ARRAY\""), "{debug}");
        assert!(debug.contains("year"), "{debug}");
    }

    #[test]
    fn lowers_tsql_format_to_bounded_temporal_formatter() {
        let plan = sql_to_logical_plan("SELECT FORMAT(event_ts, 'yyyy-MM-dd HH:mm:ss') FROM t")
            .expect("temporal FORMAT should lower through TO_CHAR");
        let debug = format!("{plan:?}");
        assert!(debug.contains("TO_CHAR"), "{debug}");
    }

    #[test]
    fn lowers_tsql_format_to_bounded_numeric_formatter() {
        let plan = sql_to_logical_plan(
            "SELECT FORMAT(CAST(actions AS DOUBLE), 'N2'), FORMAT(actions, '#,##0.00') FROM t",
        )
        .expect("numeric FORMAT should lower through TO_CHAR");
        let debug = format!("{plan:?}");
        assert!(debug.contains("TO_CHAR"), "{debug}");
    }

    #[test]
    fn bounded_pivot_lowers_to_a_grouped_projection() {
        let plan = sql_to_logical_plan(
            "SELECT * FROM (SELECT region, month, amount FROM sales) src PIVOT (SUM(amount) FOR month IN ([Jan], [Feb])) p",
        )
        .expect("bounded PIVOT should produce a normal logical plan");
        let debug = format!("{plan:?}");
        assert!(debug.contains("Aggregate"), "{debug}");
        assert!(debug.contains("Case"), "{debug}");
        assert!(debug.contains("Jan"), "{debug}");
    }

    #[test]
    fn bounded_unpivot_lowers_to_a_union_plan() {
        let plan = sql_to_logical_plan(
            "SELECT * FROM (SELECT region, Jan, Feb FROM sales) src UNPIVOT (amount FOR month IN ([Jan], [Feb])) p",
        )
        .expect("bounded UNPIVOT should produce a normal logical plan");
        let debug = format!("{plan:?}");
        assert!(debug.contains("Union"), "{debug}");
        assert!(debug.contains("Jan"), "{debug}");
        assert!(debug.contains("Feb"), "{debug}");
    }

    #[test]
    fn bounded_cross_apply_lowers_to_a_lateral_plan() {
        let plan = sql_to_logical_plan(
            "SELECT t.id, a.next_id FROM t CROSS APPLY (VALUES (1)) AS a(next_id)",
        )
        .expect("bounded CROSS APPLY should produce a normal logical plan");
        let debug = format!("{plan:?}");
        assert!(debug.contains("Join"), "{debug}");
        assert!(debug.contains("Unnest"), "{debug}");
        assert!(debug.contains("next_id"), "{debug}");
    }
}
