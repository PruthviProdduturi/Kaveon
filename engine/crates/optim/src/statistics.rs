//! Build-side selection and join placement from what the catalog knows:
//! exact row counts, and — when a table's statistics are on record —
//! bounds, null counts, distinct counts and quantiles that turn a filtered
//! scan into an estimated cardinality. Unsupported shapes and unavailable
//! statistics retain their existing plans.
use crate::rules::to_storage_predicate;
use arrow::datatypes::DataType;
use kaveon_core::{
    BinaryOp, CatalogManager, CompareOp, DataFormat, Expr, ResolvedTable, ScalarValue, StatValue,
    StoragePredicate, StorageType, TableReference, TableStatistics,
};
use kaveon_sql::logical_plan::{AggregateExpr, JoinDistribution, JoinType, LogicalPlan};
use kaveon_storage::{DeltaTableReader, IcebergReader, ParquetReader, SourceStatistics};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
};

const BROADCAST_BUILD_MAX_ROWS: u64 = 1_000_000;
/// A build side whose files exceed this many bytes as stored is not
/// broadcast whatever its row count; a bound the statistics add.
const BROADCAST_BUILD_MAX_BYTES: u64 = 256 * 1024 * 1024;
const BROADCAST_MIN_PROBE_TO_BUILD_RATIO: u64 = 4;

/// What planning knows about one relation.
#[derive(Clone, Debug)]
pub struct RelationStatistics {
    /// The exact row count of the source at the pinned version.
    pub rows: u64,
    pub columns: Vec<String>,
    /// Exact bytes from the pinned source metadata, when available.
    pub bytes_hint: Option<u64>,
    /// Column statistics for costing; `from_source` accepts only the
    /// document matching the pinned source identity.
    pub table: Option<Arc<TableStatistics>>,
}

fn aggregate_depends_on_input_order(aggregate: &AggregateExpr) -> bool {
    matches!(
        aggregate,
        AggregateExpr::Sum { .. }
            | AggregateExpr::Avg { .. }
            | AggregateExpr::StddevPop { .. }
            | AggregateExpr::StddevSamp { .. }
            | AggregateExpr::VariancePop { .. }
            | AggregateExpr::VarianceSamp { .. }
    )
}

impl RelationStatistics {
    pub fn exact(rows: u64, columns: Vec<String>) -> Self {
        Self {
            rows,
            columns,
            bytes_hint: None,
            table: None,
        }
    }

    pub fn exact_with_bytes(rows: u64, columns: Vec<String>, bytes: u64) -> Self {
        Self {
            rows,
            columns,
            bytes_hint: Some(bytes),
            table: None,
        }
    }

    /// Use source facts from one identity. Stale column statistics cannot
    /// shrink a current build's row or byte estimate for broadcast admission.
    pub fn from_source(source: &SourceStatistics, table: Option<Arc<TableStatistics>>) -> Self {
        Self {
            rows: source.row_count,
            columns: source.columns.clone(),
            bytes_hint: source.bytes,
            table: table.filter(|table| table.is_current_for(&source.identity_sha256)),
        }
    }

    /// The bytes as stored, from exact source metadata. A statistics
    /// document may itself have incomplete file sizes, so it is not a
    /// fallback for an absent source bound.
    fn bytes(&self) -> Option<u64> {
        self.bytes_hint
    }
}

fn relation_statistics(resolved: &ResolvedTable) -> Option<RelationStatistics> {
    if !matches!(resolved.storage, StorageType::Local { .. }) {
        return None;
    }
    match resolved.table.format {
        DataFormat::Parquet => {
            let metadata = ParquetReader::new(resolved.full_path()).metadata().ok()?;
            Some(RelationStatistics::exact_with_bytes(
                metadata.row_count,
                metadata
                    .schema
                    .fields()
                    .iter()
                    .map(|field| field.name().clone())
                    .collect(),
                metadata.profile.file_bytes,
            ))
        }
        DataFormat::Delta => {
            let metadata = DeltaTableReader::new(resolved.full_path())
                .metadata()
                .ok()?;
            Some(RelationStatistics::exact_with_bytes(
                metadata.row_count,
                metadata
                    .schema
                    .fields()
                    .iter()
                    .map(|field| field.name().clone())
                    .collect(),
                metadata.profile.file_bytes,
            ))
        }
        DataFormat::Iceberg => {
            let snapshot = IcebergReader::new(resolved.full_path()).snapshot().ok()?;
            Some(RelationStatistics::exact_with_bytes(
                snapshot.row_count,
                snapshot
                    .schema
                    .fields()
                    .iter()
                    .map(|field| field.name().clone())
                    .collect(),
                snapshot.total_bytes,
            ))
        }
    }
}

pub fn optimize_join_builds(plan: LogicalPlan, catalog: &CatalogManager) -> LogicalPlan {
    let plan = push_typed_join_range_filters(plan, catalog);
    let mut cache = HashMap::new();
    optimize_with_statistics(plan, &mut |table| {
        cache
            .entry(table.to_owned())
            .or_insert_with(|| {
                let resolved = catalog.resolve_table(&TableReference::parse(table)).ok()?;
                relation_statistics(&resolved)
            })
            .clone()
    })
}

/// Push direct range predicates through safe inner equijoins, then place the
/// derived predicates directly on their scans. Call this from planning paths
/// that supply their own statistics source instead of using
/// [`optimize_join_builds`].
pub fn push_typed_join_range_filters(plan: LogicalPlan, catalog: &CatalogManager) -> LogicalPlan {
    let plan = crate::rules::push_filter_down(plan);
    let plan = propagate_typed_range_filters(plan, catalog);
    crate::rules::push_filter_down(plan)
}

/// Propagate a direct range predicate across an inner equi-join only when the
/// two join keys have identical source types. Equality makes the predicate
/// redundant on the opposite side only under the same comparison semantics;
/// without exact type identity, coercions can make that rewrite unsound.
fn propagate_typed_range_filters(plan: LogicalPlan, catalog: &CatalogManager) -> LogicalPlan {
    fn visit(plan: LogicalPlan, catalog: &CatalogManager) -> LogicalPlan {
        match plan {
            LogicalPlan::Join {
                left,
                right,
                join_type,
                condition,
                assert_single_match,
                using_columns,
                distribution,
            } => {
                let mut left = visit(*left, catalog);
                let mut right = visit(*right, catalog);
                if join_type == JoinType::Inner && !assert_single_match && using_columns.is_none() {
                    let pairs = equality_column_pairs(condition.as_ref());
                    let left_ranges = direct_scan_ranges(&left);
                    let right_ranges = direct_scan_ranges(&right);
                    let mut push_left = Vec::new();
                    let mut push_right = Vec::new();
                    for (first_key, second_key) in pairs {
                        let oriented = if let (Some(left_type), Some(right_type)) = (
                            direct_scan_column_type(&left, &first_key, catalog),
                            direct_scan_column_type(&right, &second_key, catalog),
                        ) {
                            Some((
                                first_key.as_str(),
                                second_key.as_str(),
                                left_type,
                                right_type,
                            ))
                        } else if let (Some(left_type), Some(right_type)) = (
                            direct_scan_column_type(&left, &second_key, catalog),
                            direct_scan_column_type(&right, &first_key, catalog),
                        ) {
                            Some((
                                second_key.as_str(),
                                first_key.as_str(),
                                left_type,
                                right_type,
                            ))
                        } else {
                            None
                        };
                        let Some((left_key, right_key, left_type, right_type)) = oriented else {
                            continue;
                        };
                        if left_type != right_type {
                            continue;
                        }
                        for (
                            source_key,
                            target_key,
                            source_plan,
                            source_ranges,
                            target_ranges,
                            target,
                        ) in [
                            (
                                left_key,
                                right_key,
                                &left,
                                &left_ranges,
                                &right_ranges,
                                &mut push_right,
                            ),
                            (
                                right_key,
                                left_key,
                                &right,
                                &right_ranges,
                                &left_ranges,
                                &mut push_left,
                            ),
                        ] {
                            for predicate in source_ranges {
                                let Some(rewritten) = rewrite_range_key_for_scan(
                                    predicate,
                                    source_key,
                                    target_key,
                                    source_plan,
                                    catalog,
                                ) else {
                                    continue;
                                };
                                if !target_ranges.iter().any(|existing| existing == &rewritten)
                                    && !target.iter().any(|existing| existing == &rewritten)
                                {
                                    target.push(rewritten);
                                }
                            }
                        }
                    }
                    left = append_scan_filters(left, push_left);
                    right = append_scan_filters(right, push_right);
                }
                LogicalPlan::Join {
                    left: Box::new(left),
                    right: Box::new(right),
                    join_type,
                    condition,
                    assert_single_match,
                    using_columns,
                    distribution,
                }
            }
            LogicalPlan::Filter { input, predicate } => LogicalPlan::Filter {
                input: Box::new(visit(*input, catalog)),
                predicate,
            },
            LogicalPlan::Project { input, columns } => LogicalPlan::Project {
                input: Box::new(visit(*input, catalog)),
                columns,
            },
            LogicalPlan::Aggregate {
                input,
                group_by,
                aggregates,
            } => LogicalPlan::Aggregate {
                input: Box::new(visit(*input, catalog)),
                group_by,
                aggregates,
            },
            LogicalPlan::Sort { input, order_by } => LogicalPlan::Sort {
                input: Box::new(visit(*input, catalog)),
                order_by,
            },
            LogicalPlan::Limit { input, count } => LogicalPlan::Limit {
                input: Box::new(visit(*input, catalog)),
                count,
            },
            LogicalPlan::Offset { input, count } => LogicalPlan::Offset {
                input: Box::new(visit(*input, catalog)),
                count,
            },
            LogicalPlan::Distinct { input } => LogicalPlan::Distinct {
                input: Box::new(visit(*input, catalog)),
            },
            LogicalPlan::Window {
                input,
                window_exprs,
            } => LogicalPlan::Window {
                input: Box::new(visit(*input, catalog)),
                window_exprs,
            },
            LogicalPlan::Union { inputs, all } => LogicalPlan::Union {
                inputs: inputs
                    .into_iter()
                    .map(|input| visit(input, catalog))
                    .collect(),
                all,
            },
            LogicalPlan::Intersect { left, right, all } => LogicalPlan::Intersect {
                left: Box::new(visit(*left, catalog)),
                right: Box::new(visit(*right, catalog)),
                all,
            },
            LogicalPlan::Except { left, right, all } => LogicalPlan::Except {
                left: Box::new(visit(*left, catalog)),
                right: Box::new(visit(*right, catalog)),
                all,
            },
            LogicalPlan::SemiJoin {
                left,
                right,
                left_key,
                right_key,
                residual,
            } => LogicalPlan::SemiJoin {
                left: Box::new(visit(*left, catalog)),
                right: Box::new(visit(*right, catalog)),
                left_key,
                right_key,
                residual,
            },
            LogicalPlan::AntiJoin {
                left,
                right,
                left_key,
                right_key,
                residual,
                null_aware,
            } => LogicalPlan::AntiJoin {
                left: Box::new(visit(*left, catalog)),
                right: Box::new(visit(*right, catalog)),
                left_key,
                right_key,
                residual,
                null_aware,
            },
            scan @ LogicalPlan::Scan { .. } | scan @ LogicalPlan::Unnest { .. } => scan,
        }
    }

    visit(plan, catalog)
}

fn equality_column_pairs(condition: Option<&Expr>) -> Vec<(String, String)> {
    fn collect(expression: &Expr, pairs: &mut Vec<(String, String)>) {
        match expression {
            Expr::And(left, right) => {
                collect(left, pairs);
                collect(right, pairs);
            }
            Expr::BinaryOp {
                left,
                op: BinaryOp::Eq,
                right,
            } => {
                if let (Expr::Column(left), Expr::Column(right)) = (left.as_ref(), right.as_ref()) {
                    pairs.push((left.clone(), right.clone()));
                }
            }
            _ => {}
        }
    }
    let mut pairs = Vec::new();
    if let Some(condition) = condition {
        collect(condition, &mut pairs);
    }
    pairs
}

fn direct_scan_ranges(plan: &LogicalPlan) -> Vec<Expr> {
    fn scan(plan: &LogicalPlan) -> bool {
        match plan {
            LogicalPlan::Scan { .. } => true,
            LogicalPlan::Filter { input, .. } => scan(input),
            _ => false,
        }
    }
    fn collect(expression: &Expr, into: &mut Vec<Expr>) {
        match expression {
            Expr::And(left, right) => {
                collect(left, into);
                collect(right, into);
            }
            Expr::BinaryOp {
                left,
                op: BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge,
                right,
            } if matches!(left.as_ref(), Expr::Column(_))
                && matches!(right.as_ref(), Expr::Literal(_)) =>
            {
                into.push(expression.clone())
            }
            Expr::BinaryOp {
                left,
                op: BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge,
                right,
            } if matches!(right.as_ref(), Expr::Column(_))
                && matches!(left.as_ref(), Expr::Literal(_)) =>
            {
                into.push(expression.clone())
            }
            _ => {}
        }
    }
    fn filters(plan: &LogicalPlan, into: &mut Vec<Expr>) {
        if let LogicalPlan::Filter { input, predicate } = plan {
            filters(input, into);
            collect(predicate, into);
        }
    }
    if !scan(plan) {
        return Vec::new();
    }
    let mut ranges = Vec::new();
    filters(plan, &mut ranges);
    ranges
}

fn direct_scan_column_type(
    plan: &LogicalPlan,
    column_reference: &str,
    catalog: &CatalogManager,
) -> Option<DataType> {
    let mut scan = plan;
    while let LogicalPlan::Filter { input, .. } = scan {
        scan = input;
    }
    let LogicalPlan::Scan { table, alias, .. } = scan else {
        return None;
    };
    let scan_qualifier = alias
        .as_deref()
        .unwrap_or_else(|| table.rsplit('.').next().unwrap_or(table));
    let (qualifier, column) = column_reference
        .rsplit_once('.')
        .map_or((None, column_reference), |(qualifier, column)| {
            (Some(qualifier), column)
        });
    if qualifier.is_some_and(|qualifier| qualifier != scan_qualifier) {
        return None;
    }
    let schema = &catalog
        .resolve_table(&TableReference::parse(table))
        .ok()?
        .table
        .arrow_schema;
    let mut matches = schema
        .fields()
        .iter()
        .filter(|field| field.name() == column);
    let field = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    Some(field.data_type().clone())
}

fn rewrite_range_key_for_scan(
    predicate: &Expr,
    source_key: &str,
    target_key: &str,
    source_plan: &LogicalPlan,
    catalog: &CatalogManager,
) -> Option<Expr> {
    let Expr::BinaryOp { left, op, right } = predicate else {
        return None;
    };
    if !matches!(
        op,
        BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge
    ) {
        return None;
    }
    let source_column = source_key.rsplit('.').next()?;
    let rewrite = |expression: &Expr| match expression {
        Expr::Column(column)
            if column.rsplit('.').next() == Some(source_column)
                && direct_scan_column_type(source_plan, column, catalog).is_some() =>
        {
            Some(Expr::Column(target_key.to_owned()))
        }
        _ => None,
    };
    let (left, right) = match (left.as_ref(), right.as_ref()) {
        (column @ Expr::Column(_), Expr::Literal(value)) if rewrite(column).is_some() => {
            (rewrite(column)?, Expr::Literal(value.clone()))
        }
        (Expr::Literal(value), column @ Expr::Column(_)) if rewrite(column).is_some() => {
            (Expr::Literal(value.clone()), rewrite(column)?)
        }
        _ => return None,
    };
    Some(Expr::BinaryOp {
        left: Box::new(left),
        op: *op,
        right: Box::new(right),
    })
}

fn append_scan_filters(plan: LogicalPlan, predicates: Vec<Expr>) -> LogicalPlan {
    if predicates.is_empty() {
        return plan;
    }
    predicates
        .into_iter()
        .fold(plan, |input, predicate| LogicalPlan::Filter {
            input: Box::new(input),
            predicate,
        })
}

/// A relation's estimated cardinality and the bytes behind it.
#[derive(Clone, Debug)]
struct Estimate {
    rows: u64,
    bytes: Option<u64>,
    alias: String,
    columns: Vec<String>,
    /// Current-source per-column NDVs, keyed by qualified column name. These
    /// are cost hints only; they never participate in broadcast admission.
    column_ndv: HashMap<String, u64>,
    /// True only when the latest equality join used available NDVs.
    join_ndv_used: bool,
}

pub fn optimize_with_statistics(
    plan: LogicalPlan,
    statistics: &mut impl FnMut(&str) -> Option<RelationStatistics>,
) -> LogicalPlan {
    match plan {
        LogicalPlan::Join {
            left,
            right,
            join_type,
            condition,
            using_columns,
            assert_single_match,
            ..
        } => {
            // The parser builds a left-deep tree for a join chain. Before
            // optimizing each binary join independently, enumerate the two
            // connected pairings in a three-relation inner equi-join chain.
            // This is deliberately bounded: the rewrite needs exact
            // relation facts and leaves outer, USING, residual, and larger
            // join graphs to the existing conservative rules.
            if let Some(reordered) = reorder_bushy_tree_inner(
                (*left).clone(),
                (*right).clone(),
                join_type,
                condition.as_ref(),
                using_columns.as_ref(),
                false,
                statistics,
            ) {
                return reordered;
            }
            if let Some(reordered) = reorder_left_deep_inner(
                (*left).clone(),
                (*right).clone(),
                join_type,
                condition.as_ref(),
                using_columns.as_ref(),
                statistics,
            ) {
                return reordered;
            }
            if let Some(reordered) = reorder_three_way_inner(
                (*left).clone(),
                (*right).clone(),
                join_type,
                condition.as_ref(),
                using_columns.as_ref(),
                statistics,
            ) {
                return reordered;
            }
            let left = Box::new(optimize_with_statistics(*left, statistics));
            let right = Box::new(optimize_with_statistics(*right, statistics));
            let left_relation = relation(&left, statistics);
            let right_relation = relation(&right, statistics);
            let swap = if join_type == JoinType::Inner && !assert_single_match {
                left_relation.clone().zip(right_relation.clone()).and_then(
                    |(left_estimate, right_estimate)| {
                        if !left_build_is_cheaper(&left_estimate, &right_estimate)
                            || left_estimate.alias == right_estimate.alias
                        {
                            return None;
                        }
                        let reversed = reverse_keys(
                            condition.as_ref()?,
                            &left_estimate.alias,
                            &right_estimate.alias,
                        )?;
                        let columns = left_estimate
                            .columns
                            .into_iter()
                            .map(|column| format!("{}.{column}", left_estimate.alias))
                            .chain(
                                right_estimate
                                    .columns
                                    .into_iter()
                                    .map(|column| format!("{}.{column}", right_estimate.alias)),
                            )
                            .map(|name| Expr::Alias {
                                expr: Box::new(Expr::Column(name.clone())),
                                name,
                            })
                            .collect();
                        Some((reversed, columns))
                    },
                )
            } else {
                None
            };
            if let Some((condition, columns)) = swap {
                let distribution =
                    join_distribution(join_type, right_relation.as_ref(), left_relation.as_ref());
                LogicalPlan::Project {
                    input: Box::new(LogicalPlan::Join {
                        left: right,
                        right: left,
                        join_type,
                        condition: Some(condition),
                        assert_single_match,
                        using_columns: None,
                        distribution,
                    }),
                    columns,
                }
            } else {
                let distribution =
                    join_distribution(join_type, left_relation.as_ref(), right_relation.as_ref());
                LogicalPlan::Join {
                    left,
                    right,
                    join_type,
                    condition,
                    assert_single_match,
                    using_columns,
                    distribution,
                }
            }
        }
        LogicalPlan::Project { input, columns } => LogicalPlan::Project {
            input: Box::new(optimize_with_statistics(*input, statistics)),
            columns,
        },
        LogicalPlan::Filter { input, predicate } => {
            if let Some((join, residual)) = factor_common_cross_equality(&input, &predicate) {
                let join = optimize_with_statistics(join, statistics);
                match residual {
                    Some(predicate) => LogicalPlan::Filter {
                        input: Box::new(join),
                        predicate,
                    },
                    None => join,
                }
            } else {
                LogicalPlan::Filter {
                    input: Box::new(optimize_with_statistics(*input, statistics)),
                    predicate,
                }
            }
        }
        LogicalPlan::Aggregate {
            input,
            group_by,
            aggregates,
        } => {
            // Reordering joins under floating reductions changes the sequence
            // of values presented to non-associative IEEE-754 arithmetic. The
            // logical plan does not carry enough input-type information here
            // to distinguish floating from exact numeric measures, so retain
            // the written join tree for these reductions. We can still choose
            // a bounded broadcast for that same logical join order: it does
            // not reorder or swap inputs. Exact-result qualification remains
            // required because distributed execution can still change floating
            // point association.
            let input = if aggregates.iter().any(aggregate_depends_on_input_order) {
                optimize_join_distributions_preserving_order(*input, statistics)
            } else {
                optimize_with_statistics(*input, statistics)
            };
            LogicalPlan::Aggregate {
                input: Box::new(input),
                group_by,
                aggregates,
            }
        }
        LogicalPlan::Sort { input, order_by } => LogicalPlan::Sort {
            input: Box::new(optimize_with_statistics(*input, statistics)),
            order_by,
        },
        LogicalPlan::Limit { input, count } => LogicalPlan::Limit {
            input: Box::new(optimize_with_statistics(*input, statistics)),
            count,
        },
        LogicalPlan::Offset { input, count } => LogicalPlan::Offset {
            input: Box::new(optimize_with_statistics(*input, statistics)),
            count,
        },
        LogicalPlan::Distinct { input } => LogicalPlan::Distinct {
            input: Box::new(optimize_with_statistics(*input, statistics)),
        },
        LogicalPlan::Window {
            input,
            window_exprs,
        } => LogicalPlan::Window {
            input: Box::new(optimize_with_statistics(*input, statistics)),
            window_exprs,
        },
        LogicalPlan::Union { inputs, all } => LogicalPlan::Union {
            inputs: inputs
                .into_iter()
                .map(|input| optimize_with_statistics(input, statistics))
                .collect(),
            all,
        },
        LogicalPlan::Intersect { left, right, all } => LogicalPlan::Intersect {
            left: Box::new(optimize_with_statistics(*left, statistics)),
            right: Box::new(optimize_with_statistics(*right, statistics)),
            all,
        },
        LogicalPlan::Except { left, right, all } => LogicalPlan::Except {
            left: Box::new(optimize_with_statistics(*left, statistics)),
            right: Box::new(optimize_with_statistics(*right, statistics)),
            all,
        },
        LogicalPlan::SemiJoin {
            left,
            right,
            left_key,
            right_key,
            residual,
        } => LogicalPlan::SemiJoin {
            left: Box::new(optimize_with_statistics(*left, statistics)),
            right: Box::new(optimize_with_statistics(*right, statistics)),
            left_key,
            right_key,
            residual,
        },
        LogicalPlan::AntiJoin {
            left,
            right,
            left_key,
            right_key,
            residual,
            null_aware,
        } => LogicalPlan::AntiJoin {
            left: Box::new(optimize_with_statistics(*left, statistics)),
            right: Box::new(optimize_with_statistics(*right, statistics)),
            left_key,
            right_key,
            residual,
            null_aware,
        },
        scan @ LogicalPlan::Scan { .. } => scan,
        unnest @ LogicalPlan::Unnest { .. } => unnest,
    }
}

/// Keep floating reductions on a deterministic left-deep join chain. Only
/// repair comma-join trees that contain a disconnected Cartesian node; an
/// explicit connected join chain keeps its written order. These rewrites
/// require current exact source statistics and exact-result qualification.
fn optimize_join_distributions_preserving_order(
    plan: LogicalPlan,
    statistics: &mut impl FnMut(&str) -> Option<RelationStatistics>,
) -> LogicalPlan {
    match plan {
        LogicalPlan::Join {
            left,
            right,
            join_type,
            condition,
            using_columns,
            assert_single_match,
            ..
        } => {
            if (contains_cross_join(&left) || contains_cross_join(&right))
                && let Some(reordered) = reorder_bushy_tree_inner(
                    (*left).clone(),
                    (*right).clone(),
                    join_type,
                    condition.as_ref(),
                    using_columns.as_ref(),
                    true,
                    statistics,
                )
            {
                return reordered;
            }
            let left = Box::new(optimize_join_distributions_preserving_order(
                *left, statistics,
            ));
            let right = Box::new(optimize_join_distributions_preserving_order(
                *right, statistics,
            ));
            let left_relation = relation(&left, statistics);
            let right_relation = relation(&right, statistics);
            let distribution =
                join_distribution(join_type, left_relation.as_ref(), right_relation.as_ref());
            LogicalPlan::Join {
                left,
                right,
                join_type,
                condition,
                using_columns,
                assert_single_match,
                distribution,
            }
        }
        LogicalPlan::Filter { input, predicate } => LogicalPlan::Filter {
            input: Box::new(optimize_join_distributions_preserving_order(
                *input, statistics,
            )),
            predicate,
        },
        LogicalPlan::Project { input, columns } => LogicalPlan::Project {
            input: Box::new(optimize_join_distributions_preserving_order(
                *input, statistics,
            )),
            columns,
        },
        LogicalPlan::Aggregate {
            input,
            group_by,
            aggregates,
        } => LogicalPlan::Aggregate {
            input: Box::new(optimize_join_distributions_preserving_order(
                *input, statistics,
            )),
            group_by,
            aggregates,
        },
        LogicalPlan::Sort { input, order_by } => LogicalPlan::Sort {
            input: Box::new(optimize_join_distributions_preserving_order(
                *input, statistics,
            )),
            order_by,
        },
        LogicalPlan::Limit { input, count } => LogicalPlan::Limit {
            input: Box::new(optimize_join_distributions_preserving_order(
                *input, statistics,
            )),
            count,
        },
        LogicalPlan::Offset { input, count } => LogicalPlan::Offset {
            input: Box::new(optimize_join_distributions_preserving_order(
                *input, statistics,
            )),
            count,
        },
        LogicalPlan::Distinct { input } => LogicalPlan::Distinct {
            input: Box::new(optimize_join_distributions_preserving_order(
                *input, statistics,
            )),
        },
        LogicalPlan::Window {
            input,
            window_exprs,
        } => LogicalPlan::Window {
            input: Box::new(optimize_join_distributions_preserving_order(
                *input, statistics,
            )),
            window_exprs,
        },
        LogicalPlan::Union { inputs, all } => LogicalPlan::Union {
            inputs: inputs
                .into_iter()
                .map(|input| optimize_join_distributions_preserving_order(input, statistics))
                .collect(),
            all,
        },
        LogicalPlan::Intersect { left, right, all } => LogicalPlan::Intersect {
            left: Box::new(optimize_join_distributions_preserving_order(
                *left, statistics,
            )),
            right: Box::new(optimize_join_distributions_preserving_order(
                *right, statistics,
            )),
            all,
        },
        LogicalPlan::Except { left, right, all } => LogicalPlan::Except {
            left: Box::new(optimize_join_distributions_preserving_order(
                *left, statistics,
            )),
            right: Box::new(optimize_join_distributions_preserving_order(
                *right, statistics,
            )),
            all,
        },
        LogicalPlan::SemiJoin {
            left,
            right,
            left_key,
            right_key,
            residual,
        } => LogicalPlan::SemiJoin {
            left: Box::new(optimize_join_distributions_preserving_order(
                *left, statistics,
            )),
            right: Box::new(optimize_join_distributions_preserving_order(
                *right, statistics,
            )),
            left_key,
            right_key,
            residual,
        },
        LogicalPlan::AntiJoin {
            left,
            right,
            left_key,
            right_key,
            residual,
            null_aware,
        } => LogicalPlan::AntiJoin {
            left: Box::new(optimize_join_distributions_preserving_order(
                *left, statistics,
            )),
            right: Box::new(optimize_join_distributions_preserving_order(
                *right, statistics,
            )),
            left_key,
            right_key,
            residual,
            null_aware,
        },
        scan @ LogicalPlan::Scan { .. } | scan @ LogicalPlan::Unnest { .. } => scan,
    }
}

fn contains_cross_join(plan: &LogicalPlan) -> bool {
    match plan {
        LogicalPlan::Join {
            left,
            right,
            join_type,
            ..
        } => {
            *join_type == JoinType::Cross || contains_cross_join(left) || contains_cross_join(right)
        }
        LogicalPlan::Filter { input, .. }
        | LogicalPlan::Project { input, .. }
        | LogicalPlan::Aggregate { input, .. }
        | LogicalPlan::Sort { input, .. }
        | LogicalPlan::Limit { input, .. }
        | LogicalPlan::Offset { input, .. }
        | LogicalPlan::Distinct { input }
        | LogicalPlan::Window { input, .. } => contains_cross_join(input),
        LogicalPlan::Union { inputs, .. } => inputs.iter().any(contains_cross_join),
        LogicalPlan::Intersect { left, right, .. }
        | LogicalPlan::Except { left, right, .. }
        | LogicalPlan::SemiJoin { left, right, .. }
        | LogicalPlan::AntiJoin { left, right, .. } => {
            contains_cross_join(left) || contains_cross_join(right)
        }
        LogicalPlan::Scan { .. } | LogicalPlan::Unnest { .. } => false,
    }
}

/// Reorder a connected graph of four to eight plain scans with a bounded
/// subset dynamic program. Comma-join cross nodes are ignored when predicates
/// elsewhere make the complete graph connected; every equality edge crossing
/// a candidate split is retained on that join, including cycles and composite
/// equalities. Every source still needs current exact statistics. Residual,
/// outer, USING, and non-scan shapes fall through.
fn reorder_bushy_tree_inner(
    left: LogicalPlan,
    right: LogicalPlan,
    join_type: JoinType,
    condition: Option<&Expr>,
    using_columns: Option<&Vec<String>>,
    left_deep_only: bool,
    statistics: &mut impl FnMut(&str) -> Option<RelationStatistics>,
) -> Option<LogicalPlan> {
    if join_type != JoinType::Inner || condition.is_none() || using_columns.is_some() {
        return None;
    }
    let mut leaves = Vec::with_capacity(8);
    let mut conditions = Vec::with_capacity(7);
    let mut current = left;
    loop {
        let LogicalPlan::Join {
            left,
            right,
            join_type,
            condition,
            using_columns,
            ..
        } = current
        else {
            leaves.push(current);
            break;
        };
        if !matches!(join_type, JoinType::Inner | JoinType::Cross)
            || using_columns.is_some()
            || (join_type == JoinType::Cross && condition.is_some())
            || (join_type == JoinType::Inner && condition.is_none())
        {
            return None;
        }
        if let Some(condition) = condition {
            conditions.push(condition);
        }
        current = *left;
        leaves.push(*right);
    }
    leaves.reverse();
    leaves.push(right);
    conditions.reverse();
    conditions.push(condition?.clone());
    if !(4..=8).contains(&leaves.len()) {
        return None;
    }
    if leaves.iter().any(|leaf| {
        !matches!(leaf, LogicalPlan::Scan { .. })
            && !matches!(
                leaf,
                LogicalPlan::Filter { input, predicate }
                    if matches!(input.as_ref(), LogicalPlan::Scan { .. })
                        && to_storage_predicate(predicate).is_some()
            )
    }) {
        return None;
    }

    let estimates = leaves
        .iter()
        .map(|leaf| relation(leaf, statistics))
        .collect::<Option<Vec<_>>>()?;
    let aliases = estimates
        .iter()
        .map(|estimate| estimate.alias.clone())
        .collect::<Vec<_>>();
    if aliases.iter().collect::<HashSet<_>>().len() != leaves.len() {
        return None;
    }
    let mut predicates_by_edge = BTreeMap::<(usize, usize), Vec<Expr>>::new();
    for condition in &conditions {
        for (left_column, right_column) in equality_columns(condition)? {
            let left_alias = left_column.split_once('.')?.0;
            let right_alias = right_column.split_once('.')?.0;
            let left = aliases.iter().position(|alias| alias == left_alias)?;
            let right = aliases.iter().position(|alias| alias == right_alias)?;
            if left == right {
                return None;
            }
            predicates_by_edge
                .entry((left.min(right), left.max(right)))
                .or_default()
                .push(Expr::BinaryOp {
                    left: Box::new(Expr::Column(left_column)),
                    op: BinaryOp::Eq,
                    right: Box::new(Expr::Column(right_column)),
                });
        }
    }
    if predicates_by_edge.is_empty() {
        return None;
    }
    let edge_pairs = predicates_by_edge.keys().copied().collect::<Vec<_>>();
    let edge_conditions = predicates_by_edge
        .into_values()
        .map(|predicates| {
            predicates
                .into_iter()
                .reduce(|left, right| Expr::And(Box::new(left), Box::new(right)))
                .expect("each join edge has at least one predicate")
        })
        .collect::<Vec<_>>();
    let edges = edge_conditions
        .iter()
        .zip(edge_pairs)
        .map(|(condition, (left, right))| (condition, left, right))
        .collect::<Vec<_>>();
    if !mask_is_connected((1u16 << leaves.len()) - 1, &edges) {
        return None;
    }

    #[derive(Clone)]
    struct Candidate {
        cost: u64,
        partitioned_joins: u8,
        /// Prefer the written left-deep order when cardinality costing cannot
        /// distinguish alternatives. This keeps floating reductions stable
        /// and avoids choosing an arbitrary join sequence on tied estimates.
        source_order_penalty: u8,
        plan: LogicalPlan,
    }

    let full = (1u16 << leaves.len()) - 1;
    let mut estimates_by_mask = vec![None; full as usize + 1];
    let mut plans_by_mask = vec![None::<Candidate>; full as usize + 1];
    for index in 0..leaves.len() {
        let mask = 1u16 << index;
        estimates_by_mask[mask as usize] = Some(estimates[index].clone());
        plans_by_mask[mask as usize] = Some(Candidate {
            cost: 0,
            partitioned_joins: 0,
            source_order_penalty: 0,
            plan: leaves[index].clone(),
        });
    }

    // A canonical estimate for each subset makes the DP cost independent of
    // which candidate plan happened to reach that subset. The estimate is a
    // deterministic left-deep reduction of the induced tree; it is used only
    // for ranking, never to authorize a broadcast of a joined relation.
    for size in 2..=leaves.len() {
        for mask in 1u16..=full {
            if mask.count_ones() as usize != size || !mask_is_connected(mask, &edges) {
                continue;
            }
            estimates_by_mask[mask as usize] = canonical_subset_estimate(
                mask,
                &edges,
                &estimates,
                &aliases,
                &mut estimates_by_mask,
            );
            estimates_by_mask[mask as usize].as_ref()?;
            let mut best: Option<Candidate> = None;
            let anchor = 1u16 << mask.trailing_zeros();
            let mut left_mask = (mask - 1) & mask;
            while left_mask != 0 {
                let right_mask = mask ^ left_mask;
                if left_mask & anchor != 0
                    && right_mask != 0
                    && (!left_deep_only || right_mask.count_ones() == 1)
                    && mask_is_connected(left_mask, &edges)
                    && mask_is_connected(right_mask, &edges)
                    && plans_by_mask[left_mask as usize].is_some()
                    && plans_by_mask[right_mask as usize].is_some()
                {
                    let crossing = edges
                        .iter()
                        .filter(|(_, a, b)| {
                            mask & (1u16 << *a) != 0
                                && mask & (1u16 << *b) != 0
                                && (left_mask & (1u16 << *a) != 0)
                                    != (left_mask & (1u16 << *b) != 0)
                        })
                        .collect::<Vec<_>>();
                    if !crossing.is_empty() {
                        let joined = estimates_by_mask[mask as usize]
                            .as_ref()
                            .expect("canonical subset estimate initialized");
                        // Orientation is semantically commutative for this
                        // inner equality, but build placement is not. Evaluate
                        // both directions, retaining only the existing exact
                        // statistics gate for broadcast eligibility.
                        let orientations = if left_deep_only {
                            vec![(left_mask, right_mask)]
                        } else {
                            vec![(left_mask, right_mask), (right_mask, left_mask)]
                        };
                        for (oriented_left_mask, oriented_right_mask) in orientations {
                            let left_aliases = aliases_in_mask(&aliases, oriented_left_mask);
                            let right_aliases = aliases_in_mask(&aliases, oriented_right_mask);
                            let Some(oriented_conditions) = crossing
                                .iter()
                                .map(|(condition, _, _)| {
                                    orient_condition(condition, &left_aliases, &right_aliases)
                                })
                                .collect::<Option<Vec<_>>>()
                            else {
                                continue;
                            };
                            let Some(oriented) = combine_conditions(oriented_conditions) else {
                                continue;
                            };
                            let left_candidate =
                                plans_by_mask[oriented_left_mask as usize].as_ref()?;
                            let right_candidate =
                                plans_by_mask[oriented_right_mask as usize].as_ref()?;
                            let distribution = if oriented_left_mask.count_ones() == 1
                                && oriented_right_mask.count_ones() == 1
                            {
                                join_distribution(
                                    JoinType::Inner,
                                    estimates_by_mask[oriented_left_mask as usize].as_ref(),
                                    estimates_by_mask[oriented_right_mask as usize].as_ref(),
                                )
                            } else {
                                // Joined cardinalities are cost heuristics, not
                                // exact admission bounds for broadcast execution.
                                JoinDistribution::Partitioned
                            };
                            let candidate = Candidate {
                                cost: left_candidate
                                    .cost
                                    .saturating_add(right_candidate.cost)
                                    .saturating_add(joined.rows),
                                partitioned_joins: left_candidate
                                    .partitioned_joins
                                    .saturating_add(right_candidate.partitioned_joins)
                                    .saturating_add(u8::from(
                                        distribution == JoinDistribution::Partitioned,
                                    )),
                                source_order_penalty: left_candidate
                                    .source_order_penalty
                                    .saturating_add(right_candidate.source_order_penalty)
                                    .saturating_add(u8::from({
                                        let size = mask.count_ones();
                                        let source_prefix = (1u16 << size) - 1;
                                        let source_last = 1u16 << (size - 1);
                                        mask == source_prefix
                                            && (oriented_left_mask != (mask ^ source_last)
                                                || oriented_right_mask != source_last)
                                    })),
                                plan: LogicalPlan::Join {
                                    left: Box::new(left_candidate.plan.clone()),
                                    right: Box::new(right_candidate.plan.clone()),
                                    join_type: JoinType::Inner,
                                    condition: Some(oriented),
                                    assert_single_match: false,
                                    using_columns: None,
                                    distribution,
                                },
                            };
                            if best.as_ref().is_none_or(|previous| {
                                (
                                    candidate.cost,
                                    candidate.partitioned_joins,
                                    candidate.source_order_penalty,
                                ) < (
                                    previous.cost,
                                    previous.partitioned_joins,
                                    previous.source_order_penalty,
                                )
                            }) {
                                best = Some(candidate);
                            }
                        }
                    }
                }
                left_mask = (left_mask - 1) & mask;
            }
            plans_by_mask[mask as usize] = best;
        }
    }
    let plan = plans_by_mask[full as usize].take()?.plan;
    let columns = estimates
        .iter()
        .flat_map(|estimate| {
            estimate.columns.iter().map(|column| {
                let name = format!("{}.{column}", estimate.alias);
                Expr::Alias {
                    expr: Box::new(Expr::Column(name.clone())),
                    name,
                }
            })
        })
        .collect();
    Some(LogicalPlan::Project {
        input: Box::new(plan),
        columns,
    })
}

fn aliases_in_mask(aliases: &[String], mask: u16) -> Vec<&str> {
    aliases
        .iter()
        .enumerate()
        .filter(|(index, _)| mask & (1u16 << index) != 0)
        .map(|(_, alias)| alias.as_str())
        .collect()
}

fn combine_conditions(mut conditions: Vec<Expr>) -> Option<Expr> {
    let first = conditions.pop()?;
    Some(conditions.into_iter().rev().fold(first, |right, left| {
        Expr::And(Box::new(left), Box::new(right))
    }))
}

fn mask_is_connected(mask: u16, edges: &[(&Expr, usize, usize)]) -> bool {
    let Some(start) = (0..16).find(|index| mask & (1u16 << index) != 0) else {
        return false;
    };
    let mut reached = 1u16 << start;
    loop {
        let previous = reached;
        for (_, left, right) in edges {
            let left_bit = 1u16 << *left;
            let right_bit = 1u16 << *right;
            if reached & left_bit != 0 {
                reached |= right_bit & mask;
            }
            if reached & right_bit != 0 {
                reached |= left_bit & mask;
            }
        }
        if reached == previous {
            return reached == mask;
        }
    }
}

fn canonical_subset_estimate(
    mask: u16,
    edges: &[(&Expr, usize, usize)],
    estimates: &[Estimate],
    aliases: &[String],
    memo: &mut [Option<Estimate>],
) -> Option<Estimate> {
    if let Some(estimate) = memo[mask as usize].as_ref() {
        return Some(estimate.clone());
    }
    // Remove the highest-index induced leaf while retaining connectivity.
    for index in (0..estimates.len()).rev() {
        let bit = 1u16 << index;
        if mask & bit == 0 || mask.count_ones() <= 1 {
            continue;
        }
        let rest = mask ^ bit;
        if !mask_is_connected(rest, edges) {
            continue;
        }
        let crossing = edges
            .iter()
            .filter(|(_, left, right)| {
                mask & (1u16 << *left) != 0
                    && mask & (1u16 << *right) != 0
                    && ((rest & (1u16 << *left)) != 0) != ((rest & (1u16 << *right)) != 0)
            })
            .collect::<Vec<_>>();
        if crossing.is_empty() {
            return None;
        }
        let base = canonical_subset_estimate(rest, edges, estimates, aliases, memo)?;
        // Alias ownership in the estimate does not determine equality lookup;
        // the qualified key names do. Keep the canonical orientation stable.
        let rest_aliases = aliases_in_mask(aliases, rest);
        let conditions = crossing
            .iter()
            .map(|(condition, _, _)| {
                orient_condition(condition, &rest_aliases, &[aliases[index].as_str()])
            })
            .collect::<Option<Vec<_>>>()?;
        let oriented = combine_conditions(conditions)?;
        let joined = estimate_join(&base, &estimates[index], &oriented);
        let base = Estimate {
            alias: "__join".into(),
            ..joined
        };
        memo[mask as usize] = Some(base.clone());
        return Some(base);
    }
    None
}

/// Reorder a bounded left-deep inner equi-join chain when every leaf has exact
/// source statistics. The parser emits a left-deep tree, so the search only
/// considers connected left-deep build orders. Keeping the cap bounded prevents
/// factorial planning work from becoming a query-time denial of service while
/// covering common star/snowflake join shapes through eight relations. Unsupported outer,
/// `USING`, and residual joins remain on the conservative path.
fn reorder_left_deep_inner(
    left: LogicalPlan,
    right: LogicalPlan,
    join_type: JoinType,
    condition: Option<&Expr>,
    using_columns: Option<&Vec<String>>,
    statistics: &mut impl FnMut(&str) -> Option<RelationStatistics>,
) -> Option<LogicalPlan> {
    if join_type != JoinType::Inner || condition.is_none() || using_columns.is_some() {
        return None;
    }
    let mut leaves = Vec::with_capacity(8);
    let mut conditions = Vec::with_capacity(7);
    let mut current = left;
    loop {
        let LogicalPlan::Join {
            left,
            right,
            join_type,
            condition,
            using_columns,
            ..
        } = current
        else {
            leaves.push(current);
            break;
        };
        if join_type != JoinType::Inner || condition.is_none() || using_columns.is_some() {
            return None;
        }
        conditions.push(condition?);
        current = *left;
        leaves.push(*right);
    }
    // The loop collected the inner leaves in reverse nesting order.
    // Reconstruct the written left-deep order, then append the top relation.
    leaves.reverse();
    leaves.push(right);
    conditions.reverse();
    conditions.push(condition?.clone());
    if !(4..=8).contains(&leaves.len()) || conditions.len() != leaves.len() - 1 {
        return None;
    }

    let estimates = leaves
        .iter()
        .map(|leaf| relation(leaf, statistics))
        .collect::<Option<Vec<_>>>()?;
    let aliases = estimates
        .iter()
        .map(|estimate| estimate.alias.clone())
        .collect::<Vec<_>>();
    if aliases.iter().collect::<HashSet<_>>().len() != leaves.len() {
        return None;
    }
    let edges = conditions
        .iter()
        .map(|condition| {
            let pair = condition_alias_pair(condition)?;
            let left = aliases.iter().position(|alias| alias == &pair.0)?;
            let right = aliases.iter().position(|alias| alias == &pair.1)?;
            Some((condition, left, right))
        })
        .collect::<Option<Vec<_>>>()?;
    if edges.iter().any(|(_, left, right)| left == right) {
        return None;
    }

    // The recursive search carries immutable plan inputs plus the evolving
    // state explicitly; keeping those arguments visible makes the bounded
    // enumeration easier to audit than hiding them in mutable global state.
    #[allow(clippy::too_many_arguments)]
    fn search(
        leaves: &[LogicalPlan],
        estimates: &[Estimate],
        aliases: &[String],
        edges: &[(&Expr, usize, usize)],
        selected: Vec<usize>,
        plan: LogicalPlan,
        cost: JoinCost,
        joined: Estimate,
        best: &mut Option<(JoinCost, LogicalPlan)>,
    ) {
        if selected.len() == leaves.len() {
            if best.as_ref().is_none_or(|(previous, _)| cost < *previous) {
                *best = Some((cost, plan));
            }
            return;
        }
        let selected_set = selected.iter().copied().collect::<HashSet<_>>();
        for (condition, left, right) in edges {
            let new_index = if selected_set.contains(left) && !selected_set.contains(right) {
                *right
            } else if selected_set.contains(right) && !selected_set.contains(left) {
                *left
            } else {
                continue;
            };
            if selected.contains(&new_index) {
                continue;
            }
            let left_aliases = selected
                .iter()
                .map(|index| aliases[*index].as_str())
                .collect::<Vec<_>>();
            let oriented =
                match orient_condition(condition, &left_aliases, &[aliases[new_index].as_str()]) {
                    Some(oriented) => oriented,
                    None => continue,
                };
            let next_estimate = estimate_join(&joined, &estimates[new_index], condition);
            let next_cost = cost.then_attach(&estimates[new_index], &next_estimate);
            let next_plan = LogicalPlan::Join {
                left: Box::new(plan.clone()),
                right: Box::new(leaves[new_index].clone()),
                join_type: JoinType::Inner,
                condition: Some(oriented),
                assert_single_match: false,
                using_columns: None,
                distribution: join_distribution(
                    JoinType::Inner,
                    Some(&Estimate {
                        rows: cost.distribution_rows,
                        bytes: Some(cost.bytes),
                        alias: "__join".into(),
                        columns: selected
                            .iter()
                            .flat_map(|index| estimates[*index].columns.iter().cloned())
                            .collect(),
                        column_ndv: HashMap::new(),
                        join_ndv_used: false,
                    }),
                    Some(&estimates[new_index]),
                ),
            };
            let mut next_selected = selected.clone();
            next_selected.push(new_index);
            search(
                leaves,
                estimates,
                aliases,
                edges,
                next_selected,
                next_plan,
                next_cost,
                next_estimate,
                best,
            );
        }
    }

    let mut best = None;
    for (condition, left, right) in &edges {
        for (first, second) in [(*left, *right), (*right, *left)] {
            let first_join = build_inner_join(
                leaves[first].clone(),
                leaves[second].clone(),
                condition,
                aliases[first].as_str(),
                aliases[second].as_str(),
                &estimates[first],
                &estimates[second],
            )?;
            let selected = vec![first, second];
            let joined = estimate_join(&estimates[first], &estimates[second], condition);
            let cost = JoinCost::for_pair(&estimates[first], &estimates[second], &joined);
            search(
                &leaves, &estimates, &aliases, &edges, selected, first_join, cost, joined,
                &mut best,
            );
        }
    }
    let (_, plan) = best?;
    let columns = estimates
        .iter()
        .flat_map(|estimate| {
            estimate.columns.iter().map(|column| {
                let name = format!("{}.{column}", estimate.alias);
                Expr::Alias {
                    expr: Box::new(Expr::Column(name.clone())),
                    name,
                }
            })
        })
        .collect();
    Some(LogicalPlan::Project {
        input: Box::new(plan),
        columns,
    })
}

/// Prefer the relation with the smaller known serialized footprint when both
/// sides expose byte statistics. Fall back to row counts when bytes are
/// unavailable on either side; mixing a known byte value with an unknown one
/// would make the comparison appear more precise than it is.
fn left_build_is_cheaper(left: &Estimate, right: &Estimate) -> bool {
    match (left.bytes, right.bytes) {
        (Some(left_bytes), Some(right_bytes)) if left_bytes != right_bytes => {
            left_bytes < right_bytes
        }
        _ => left.rows < right.rows,
    }
}

fn join_distribution(
    join_type: JoinType,
    probe: Option<&Estimate>,
    build: Option<&Estimate>,
) -> JoinDistribution {
    let Some((probe, build)) = probe.zip(build) else {
        return JoinDistribution::Partitioned;
    };
    // A right-side broadcast is also semantics-preserving for a left outer
    // join: the probe side remains the preserved left relation, while the
    // build side is replicated exactly as in the partitioned operator.  Do
    // not apply this to RIGHT/FULL joins because that would require swapping
    // the preserved side or a left-broadcast distribution.
    if matches!(join_type, JoinType::Inner | JoinType::Left)
        && build.rows <= BROADCAST_BUILD_MAX_ROWS
        && build
            .bytes
            .is_some_and(|bytes| bytes <= BROADCAST_BUILD_MAX_BYTES)
        && probe.rows
            >= build
                .rows
                .saturating_mul(BROADCAST_MIN_PROBE_TO_BUILD_RATIO)
    {
        JoinDistribution::BroadcastRight
    } else {
        JoinDistribution::Partitioned
    }
}

/// The estimate for a direct scan, or a filter straight over one whose
/// cardinality the table's statistics can estimate; `None` for anything
/// else (reordering a derived relation needs output-schema contracts this
/// pass does not have).
fn relation(
    plan: &LogicalPlan,
    stats: &mut impl FnMut(&str) -> Option<RelationStatistics>,
) -> Option<Estimate> {
    if let LogicalPlan::Limit { input, count } = plan {
        let mut estimate = relation(input, stats)?;
        let source_rows = estimate.rows;
        estimate.rows = estimate.rows.min(*count as u64);
        estimate.bytes = estimate.bytes.map(|bytes| {
            let selectivity = if source_rows == 0 {
                0.0
            } else {
                estimate.rows as f64 / source_rows as f64
            };
            scaled_upper_bound(bytes, selectivity)
        });
        return Some(estimate);
    }
    if let LogicalPlan::Offset { input, count } = plan {
        let mut estimate = relation(input, stats)?;
        let source_rows = estimate.rows;
        estimate.rows = source_rows.saturating_sub(*count as u64);
        estimate.bytes = estimate.bytes.map(|bytes| {
            let selectivity = if source_rows == 0 {
                0.0
            } else {
                estimate.rows as f64 / source_rows as f64
            };
            scaled_upper_bound(bytes, selectivity)
        });
        return Some(estimate);
    }
    // DISTINCT can only reduce cardinality and preserves the projected row width.
    // Retain the input upper bound so a bounded distinct build can still use
    // a safe broadcast join decision.
    if let LogicalPlan::Distinct { input } = plan {
        return relation(input, stats);
    }

    // A projection that only forwards or renames columns preserves the
    // relation's cardinality and storage footprint. Keep the exact source
    // estimate visible through that wrapper so a subquery does not disable a
    // safe broadcast decision. Computed expressions are deliberately left
    // opaque: their selectivity and width are not known here.
    if let LogicalPlan::Project { input, columns } = plan {
        let mut estimate = relation(input, stats)?;
        let mut projected = Vec::with_capacity(columns.len());
        for expression in columns {
            match expression {
                Expr::Column(name) => projected.push(name.clone()),
                Expr::Alias { expr, name } if matches!(expr.as_ref(), Expr::Column(_)) => {
                    projected.push(name.clone())
                }
                _ => return None,
            }
        }
        estimate.columns = projected;
        return Some(estimate);
    }
    // Ordering is row-preserving and does not change the stored relation
    // width. Retain exact source statistics through a sorted subquery; the
    // physical sort still accounts for its own memory and spill budget.
    if let LogicalPlan::Sort { input, .. } = plan {
        return relation(input, stats);
    }

    // A filter over a bounded/derived relation cannot make that relation
    // larger.  Keep the input's upper bound when the filter is not directly
    // over a scan; the direct-scan case below still uses column statistics to
    // estimate selectivity.  This lets a query such as
    // `FROM (SELECT ... LIMIT 1000) s WHERE ...` retain its safe broadcast
    // bound instead of falling back to a partitioned join merely because the
    // predicate is outside the subquery.
    if let LogicalPlan::Filter { input, .. } = plan
        && !matches!(input.as_ref(), LogicalPlan::Scan { .. })
    {
        return relation(input, stats);
    }

    let (scan, predicate) = match plan {
        LogicalPlan::Filter { input, predicate } => (input.as_ref(), Some(predicate)),
        other => (other, None),
    };
    let LogicalPlan::Scan {
        table,
        alias,
        columns,
    } = scan
    else {
        return None;
    };
    let stats = stats(table)?;
    let alias = alias
        .clone()
        .unwrap_or_else(|| table.rsplit('.').next().unwrap_or(table).to_owned());
    let selectivity = match predicate {
        Some(predicate) => stats
            .table
            .as_ref()
            .map_or(1.0, |table| filter_selectivity(predicate, table)),
        None => 1.0,
    };
    let rows = scaled_upper_bound(stats.rows, selectivity);
    let bytes = stats
        .bytes()
        .map(|bytes| scaled_upper_bound(bytes, selectivity));
    let column_ndv = stats
        .table
        .as_ref()
        .map(|table| {
            columns
                .as_ref()
                .unwrap_or(&stats.columns)
                .iter()
                .filter_map(|column| {
                    table
                        .column(column)
                        .and_then(|statistics| statistics.distinct_count())
                        .map(|ndv| (format!("{alias}.{column}"), ndv.min(rows)))
                })
                .collect()
        })
        .unwrap_or_default();
    Some(Estimate {
        rows,
        bytes,
        alias,
        columns: columns.clone().unwrap_or(stats.columns),
        column_ndv,
        join_ndv_used: false,
    })
}

/// Scale a source statistic without understating a non-empty filtered
/// relation. Rounding a small estimate down to zero can incorrectly make a
/// build look free and trigger an unsafe broadcast decision.
fn scaled_upper_bound(value: u64, selectivity: f64) -> u64 {
    if value == 0 || selectivity <= 0.0 {
        return 0;
    }
    let scaled = value as f64 * selectivity;
    if !scaled.is_finite() || scaled >= u64::MAX as f64 {
        u64::MAX
    } else {
        scaled.ceil() as u64
    }
}

/// The fraction of a table's rows a filter keeps, from the table's
/// statistics: an upper bound (1.0) for anything the statistics cannot
/// judge, so an estimate never understates a side.
pub fn filter_selectivity(predicate: &Expr, table: &TableStatistics) -> f64 {
    let Some(predicate) = to_storage_predicate(predicate) else {
        return 1.0;
    };
    predicate_selectivity(&predicate, table).clamp(0.0, 1.0)
}

/// The same over a storage predicate (a pushed-down scan filter).
pub fn predicate_selectivity(predicate: &StoragePredicate, table: &TableStatistics) -> f64 {
    let column = |name: &str| {
        table
            .column(name)
            .or_else(|| table.column(name.rsplit('.').next().unwrap_or(name)))
    };
    let selectivity = match predicate {
        StoragePredicate::Compare {
            column: name,
            op,
            value,
        } => column(name).map_or(1.0, |column| {
            compare_selectivity(column, *op, value, table.rows)
        }),
        StoragePredicate::IsNull { column: name } => column(name).map_or(1.0, |column| {
            null_fraction(column, table.rows).unwrap_or(1.0)
        }),
        StoragePredicate::IsNotNull { column: name } => column(name).map_or(1.0, |column| {
            1.0 - null_fraction(column, table.rows).unwrap_or(0.0)
        }),
        StoragePredicate::In {
            column: name,
            values,
        } => column(name).map_or(1.0, |column| {
            values
                .iter()
                .map(|value| compare_selectivity(column, CompareOp::Eq, value, table.rows))
                .sum::<f64>()
        }),
        StoragePredicate::And(children) => conjunction_selectivity(children, table),
        StoragePredicate::Or(children) => disjunction_range_selectivity(children, table)
            .unwrap_or_else(|| {
                children
                    .iter()
                    .map(|child| predicate_selectivity(child, table))
                    .fold(0.0, |a, b| a + b - a * b)
            }),
        StoragePredicate::Not(inner) => match inner.as_ref() {
            // A pattern's selectivity is unknown either way.
            StoragePredicate::Like { .. } => 1.0,
            inner => 1.0 - predicate_selectivity(inner, table),
        },
        StoragePredicate::Like { .. } => 1.0,
    };
    selectivity.clamp(0.0, 1.0)
}

/// Estimate an OR of ranges on one column as the union of their intervals.
/// The independence formula is badly biased for these clauses (`x < a OR
/// x >= b` is disjoint, not independent), which can understate a filtered
/// build side and distort both join ordering and broadcast admission.
/// Unsupported or mixed-column disjunctions retain the conservative legacy
/// estimate until their joint distribution can be measured.
fn disjunction_range_selectivity(
    children: &[StoragePredicate],
    table: &TableStatistics,
) -> Option<f64> {
    let column = |name: &str| {
        table
            .column(name)
            .or_else(|| table.column(name.rsplit('.').next().unwrap_or(name)))
    };
    let mut ranges: Vec<(
        &str,
        &kaveon_core::ColumnStatistics,
        Option<Bound>,
        Option<Bound>,
    )> = Vec::new();
    fn collect<'a>(
        predicate: &'a StoragePredicate,
        column: &impl Fn(&str) -> Option<&'a kaveon_core::ColumnStatistics>,
        ranges: &mut Vec<(
            &'a str,
            &'a kaveon_core::ColumnStatistics,
            Option<Bound>,
            Option<Bound>,
        )>,
    ) -> Option<()> {
        match predicate {
            StoragePredicate::Or(children) => {
                for child in children {
                    collect(child, column, ranges)?;
                }
            }
            StoragePredicate::Compare {
                column: name,
                op: op @ (CompareOp::Lt | CompareOp::Le | CompareOp::Gt | CompareOp::Ge),
                value,
            } => {
                let stats = column(name)?;
                let point = scalar_number(&value.coerced_for(&stats.data_type))?;
                if !point.is_finite() {
                    return None;
                }
                let (low, high) = match op {
                    CompareOp::Lt => (None, Some((point, false))),
                    CompareOp::Le => (None, Some((point, true))),
                    CompareOp::Gt => (Some((point, false)), None),
                    CompareOp::Ge => (Some((point, true)), None),
                    _ => unreachable!("range operators were matched above"),
                };
                ranges.push((stats.name.as_str(), stats, low, high));
            }
            _ => return None,
        }
        Some(())
    }
    for child in children {
        collect(child, &column, &mut ranges)?;
    }
    let name = ranges.first()?.0.to_owned();
    let stats = ranges.first()?.1;
    if ranges.iter().any(|(other, _, _, _)| *other != name) {
        return None;
    }
    ranges.sort_by(
        |(_, _, first_low, _), (_, _, second_low, _)| match (first_low, second_low) {
            (None, None) => std::cmp::Ordering::Equal,
            (None, Some(_)) => std::cmp::Ordering::Less,
            (Some(_), None) => std::cmp::Ordering::Greater,
            (Some((first, first_inclusive)), Some((second, second_inclusive))) => first
                .total_cmp(second)
                .then_with(|| second_inclusive.cmp(first_inclusive)),
        },
    );

    let mut merged: Vec<(Option<Bound>, Option<Bound>)> = Vec::new();
    for (_, _, low, high) in ranges {
        let Some((_, current_high)) = merged.last_mut() else {
            merged.push((low, high));
            continue;
        };
        let touches = match (*current_high, low) {
            (None, _) | (_, None) => true,
            (Some((end, end_inclusive)), Some((start, start_inclusive))) => {
                end > start || (end == start && (end_inclusive || start_inclusive))
            }
        };
        if !touches {
            merged.push((low, high));
            continue;
        }
        *current_high = match (*current_high, high) {
            (None, _) | (_, None) => None,
            (Some(current), Some(next)) if next.0 > current.0 => Some(next),
            (Some(current), Some(next)) if next.0 < current.0 => Some(current),
            (Some((point, inclusive)), Some((_, next_inclusive))) => {
                Some((point, inclusive || next_inclusive))
            }
        };
    }
    Some(
        merged
            .into_iter()
            .map(|(low, high)| range_selectivity(stats, low, high, table.rows))
            .sum::<f64>()
            .clamp(0.0, 1.0),
    )
}

/// One end of a range: the value and whether it is included.
type Bound = (f64, bool);

/// A conjunction's selectivity: range terms on one numeric column
/// (`x >= a AND x < b`) are one interval, judged from the quantiles or
/// interpolated between the bounds; every other term is independent.
fn conjunction_selectivity(children: &[StoragePredicate], table: &TableStatistics) -> f64 {
    let column = |name: &str| {
        table
            .column(name)
            .or_else(|| table.column(name.rsplit('.').next().unwrap_or(name)))
    };
    // Per column: the tightest lower and upper bound among the range terms.
    let mut ranges: Vec<(&str, Option<Bound>, Option<Bound>)> = Vec::new();
    let mut rest = 1.0;
    for child in children {
        let range = match child {
            StoragePredicate::Compare {
                column: name,
                op: op @ (CompareOp::Lt | CompareOp::Le | CompareOp::Gt | CompareOp::Ge),
                value,
            } => column(name).and_then(|stats| {
                let point = scalar_number(&value.coerced_for(&stats.data_type))?;
                Some((name.as_str(), *op, point))
            }),
            _ => None,
        };
        let Some((name, op, point)) = range else {
            rest *= predicate_selectivity(child, table);
            continue;
        };
        let entry = match ranges.iter_mut().find(|(column, _, _)| *column == name) {
            Some(entry) => entry,
            None => {
                ranges.push((name, None, None));
                ranges.last_mut().expect("just pushed")
            }
        };
        let tighter = |current: Option<Bound>, next: Bound, lower: bool| match current {
            None => Some(next),
            Some(current) => {
                let keep_next = if lower {
                    next.0 > current.0 || (next.0 == current.0 && !next.1)
                } else {
                    next.0 < current.0 || (next.0 == current.0 && !next.1)
                };
                Some(if keep_next { next } else { current })
            }
        };
        match op {
            CompareOp::Gt => entry.1 = tighter(entry.1, (point, false), true),
            CompareOp::Ge => entry.1 = tighter(entry.1, (point, true), true),
            CompareOp::Lt => entry.2 = tighter(entry.2, (point, false), false),
            _ => entry.2 = tighter(entry.2, (point, true), false),
        }
    }
    for (name, low, high) in ranges {
        let stats = column(name).expect("a ranged column has statistics");
        rest *= range_selectivity(stats, low, high, table.rows);
    }
    rest
}

/// The fraction of a column's rows inside `[low, high]` (each end open or
/// closed, or unbounded): from the quantiles when the column was read,
/// else interpolated between the column's bounds; the non-null share when
/// the statistics cannot judge it.
fn range_selectivity(
    column: &kaveon_core::ColumnStatistics,
    low: Option<Bound>,
    high: Option<Bound>,
    rows: u64,
) -> f64 {
    let non_null = 1.0 - null_fraction(column, rows).unwrap_or(0.0);
    if let (Some(low), Some(high)) = (low, high)
        && (low.0 > high.0 || (low.0 == high.0 && !(low.1 && high.1)))
    {
        return 0.0;
    }
    if let Some(histogram) = &column.histogram
        && let Some(fraction) = histogram.fraction_between(low, high)
    {
        return fraction * non_null;
    }
    if let Some(quantiles) = &column.quantiles
        && !quantiles.is_empty()
    {
        return quantiles.fraction_between(low, high) * non_null;
    }
    let (Some(min), Some(max)) = (
        column.min.as_ref().and_then(StatValue::to_f64),
        column.max.as_ref().and_then(StatValue::to_f64),
    ) else {
        return non_null;
    };
    if let Some(low) = low
        && low.0 > max
    {
        return 0.0;
    }
    if let Some(high) = high
        && high.0 < min
    {
        return 0.0;
    }
    if max <= min {
        return non_null;
    }
    let position = |point: f64| ((point - min) / (max - min)).clamp(0.0, 1.0);
    let from = low.map_or(0.0, |(point, _)| position(point));
    let to = high.map_or(1.0, |(point, _)| position(point));
    (to - from).max(0.0) * non_null
}

fn null_fraction(column: &kaveon_core::ColumnStatistics, rows: u64) -> Option<f64> {
    let nulls = column.null_count?;
    (rows > 0).then(|| nulls as f64 / rows as f64)
}

/// The selectivity of `column op value` from the column's bounds, distinct
/// count and quantiles; 1.0 when they cannot judge it.
fn compare_selectivity(
    column: &kaveon_core::ColumnStatistics,
    op: CompareOp,
    value: &ScalarValue,
    rows: u64,
) -> f64 {
    let value = value.coerced_for(&column.data_type);
    let non_null = 1.0 - null_fraction(column, rows).unwrap_or(0.0);
    let min = column.min.as_ref().and_then(StatValue::to_scalar);
    let max = column.max.as_ref().and_then(StatValue::to_scalar);
    if !kaveon_core::statistics::bounds_may_match(min.clone(), max.clone(), op, &value) {
        return 0.0;
    }
    match op {
        CompareOp::Eq => match column.distinct_count() {
            Some(distinct) if distinct > 0 => (non_null / distinct as f64).min(non_null),
            _ => non_null,
        },
        CompareOp::Ne => match column.distinct_count() {
            Some(distinct) if distinct > 0 => non_null * (1.0 - 1.0 / distinct as f64),
            _ => non_null,
        },
        CompareOp::Lt | CompareOp::Le | CompareOp::Gt | CompareOp::Ge => {
            let Some(point) = scalar_number(&value) else {
                return non_null;
            };
            match op {
                CompareOp::Lt => range_selectivity(column, None, Some((point, false)), rows),
                CompareOp::Le => range_selectivity(column, None, Some((point, true)), rows),
                CompareOp::Gt => range_selectivity(column, Some((point, false)), None, rows),
                _ => range_selectivity(column, Some((point, true)), None, rows),
            }
        }
    }
}

fn scalar_number(value: &ScalarValue) -> Option<f64> {
    match value {
        ScalarValue::Int64(value) => Some(*value as f64),
        ScalarValue::Float64(value) => Some(*value),
        ScalarValue::Decimal128 { value, scale, .. } => {
            Some(*value as f64 / 10f64.powi(i32::from(*scale)))
        }
        _ => None,
    }
}

/// Reorder one left-deep chain when all three leaves have exact source
/// statistics.  The parser's join tree for `a JOIN b ... JOIN c` contains
/// only two join edges, so there are two meaningful connected starting pairs:
/// the written pair and the pair formed by the top edge.  Exhaustively
/// comparing those two choices gives the useful part of a cost model without
/// making statistics-based rewrites speculative for arbitrary join graphs.
fn reorder_three_way_inner(
    left: LogicalPlan,
    right: LogicalPlan,
    join_type: JoinType,
    condition: Option<&Expr>,
    using_columns: Option<&Vec<String>>,
    statistics: &mut impl FnMut(&str) -> Option<RelationStatistics>,
) -> Option<LogicalPlan> {
    if join_type != JoinType::Inner || condition.is_none() || using_columns.is_some() {
        return None;
    }
    let LogicalPlan::Join {
        left: first,
        right: second,
        join_type: first_type,
        condition: first_condition,
        using_columns: first_using,
        ..
    } = left
    else {
        return None;
    };
    if first_type != JoinType::Inner || first_condition.is_none() || first_using.is_some() {
        return None;
    }

    let leaves = vec![*first, *second, right];
    let mut estimates = Vec::with_capacity(3);
    for leaf in &leaves {
        estimates.push(relation(leaf, statistics)?);
    }
    let aliases = estimates
        .iter()
        .map(|estimate| estimate.alias.clone())
        .collect::<Vec<_>>();
    if aliases.iter().collect::<HashSet<_>>().len() != 3 {
        return None;
    }
    let first_edge = condition_alias_pair(first_condition.as_ref()?)?;
    let second_edge = condition_alias_pair(condition?)?;
    if !edge_is_between(&first_edge, &aliases[0], &aliases[1]) {
        return None;
    }
    if !second_edge.0.eq(&aliases[2]) && !second_edge.1.eq(&aliases[2]) {
        return None;
    }
    if !second_edge.0.eq(&aliases[0])
        && !second_edge.1.eq(&aliases[0])
        && !second_edge.0.eq(&aliases[1])
        && !second_edge.1.eq(&aliases[1])
    {
        return None;
    }

    // Candidate 0 is the written pair. Candidate 1 starts with the pair on
    // the top edge, then attaches the remaining leaf through the other edge.
    // Each pair is evaluated in both orientations so a smaller exact build can
    // be placed on the right and broadcast when that is the cheaper safe plan.
    let top_other = if second_edge.0 == aliases[2] {
        aliases.iter().position(|alias| alias == &second_edge.1)?
    } else if second_edge.1 == aliases[2] {
        aliases.iter().position(|alias| alias == &second_edge.0)?
    } else {
        return None;
    };
    let remaining = (0..3).find(|index| *index != top_other && *index != 2)?;
    let candidates = [
        (0usize, 1usize, 2usize, first_condition.as_ref()?, condition),
        (
            top_other,
            2,
            remaining,
            condition?,
            first_condition.as_ref(),
        ),
    ];
    let mut best: Option<(JoinCost, u8, usize, LogicalPlan)> = None;
    for (candidate_index, (pair_left, pair_right, remaining, pair_condition, attach_condition)) in
        candidates.into_iter().enumerate()
    {
        if pair_left == pair_right || pair_left >= 3 || pair_right >= 3 || remaining >= 3 {
            continue;
        }
        for (oriented_left, oriented_right) in [(pair_left, pair_right), (pair_right, pair_left)] {
            let pair_estimate = estimate_join(
                &estimates[pair_left],
                &estimates[pair_right],
                pair_condition,
            );
            let pair_cost = JoinCost::for_pair(
                &estimates[pair_left],
                &estimates[pair_right],
                &pair_estimate,
            );
            let final_estimate =
                estimate_join(&pair_estimate, &estimates[remaining], attach_condition?);
            let cost = pair_cost.then_attach(&estimates[remaining], &final_estimate);
            let first_distribution = join_distribution(
                JoinType::Inner,
                Some(&estimates[oriented_left]),
                Some(&estimates[oriented_right]),
            );
            let first_join = build_inner_join(
                leaves[oriented_left].clone(),
                leaves[oriented_right].clone(),
                pair_condition,
                &estimates[oriented_left].alias,
                &estimates[oriented_right].alias,
                &estimates[oriented_left],
                &estimates[oriented_right],
            )?;
            let intermediate = pair_cost;
            let remaining_alias = &estimates[remaining].alias;
            let left_aliases = [
                estimates[pair_left].alias.as_str(),
                estimates[pair_right].alias.as_str(),
            ];
            let oriented = orient_condition(attach_condition?, &left_aliases, &[remaining_alias])?;
            let intermediate_estimate = Estimate {
                rows: intermediate.distribution_rows,
                bytes: Some(intermediate.bytes),
                alias: "__join".into(),
                columns: estimates[pair_left]
                    .columns
                    .iter()
                    .chain(estimates[pair_right].columns.iter())
                    .cloned()
                    .collect(),
                column_ndv: HashMap::new(),
                join_ndv_used: false,
            };
            let final_distribution = join_distribution(
                JoinType::Inner,
                Some(&intermediate_estimate),
                Some(&estimates[remaining]),
            );
            let partitioned_joins = u8::from(first_distribution == JoinDistribution::Partitioned)
                + u8::from(final_distribution == JoinDistribution::Partitioned);
            let final_plan = LogicalPlan::Join {
                left: Box::new(first_join),
                right: Box::new(leaves[remaining].clone()),
                join_type: JoinType::Inner,
                condition: Some(oriented),
                assert_single_match: false,
                using_columns: None,
                distribution: final_distribution,
            };
            if best.as_ref().is_none_or(
                |(previous_cost, previous_partitioned, previous_index, _)| {
                    (cost, partitioned_joins, candidate_index)
                        < (*previous_cost, *previous_partitioned, *previous_index)
                },
            ) {
                best = Some((cost, partitioned_joins, candidate_index, final_plan));
            }
        }
    }
    let (_, _, _, plan) = best?;
    // A reordered inner join changes physical field order. Keep the original
    // SQL contract explicitly, just as the existing binary swap does.
    let columns = estimates
        .iter()
        .flat_map(|estimate| {
            estimate.columns.iter().map(|column| {
                let name = format!("{}.{column}", estimate.alias);
                Expr::Alias {
                    expr: Box::new(Expr::Column(name.clone())),
                    name,
                }
            })
        })
        .collect();
    Some(LogicalPlan::Project {
        input: Box::new(plan),
        columns,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct JoinCost {
    /// Sum of estimated intermediate output rows, used only to compare join
    /// orders. Equality NDV estimates are explicitly heuristic.
    rows: u64,
    /// Preserve the previous conservative scoring when no useful NDV exists.
    fallback_rows: u64,
    /// Legacy cardinality bound passed to distribution selection. NDV-based
    /// costs must never make a broadcast build appear safer than before.
    distribution_rows: u64,
    bytes: u64,
}

impl JoinCost {
    fn for_pair(left: &Estimate, right: &Estimate, joined: &Estimate) -> Self {
        Self {
            rows: if joined.join_ndv_used {
                joined.rows
            } else {
                left.rows.max(right.rows)
            },
            fallback_rows: left.rows.max(right.rows),
            distribution_rows: left.rows.max(right.rows),
            bytes: match (left.bytes, right.bytes) {
                (Some(left), Some(right)) => left.max(right),
                _ => u64::MAX,
            },
        }
    }

    fn then_attach(self, relation: &Estimate, joined: &Estimate) -> Self {
        Self {
            rows: self.rows.saturating_add(if joined.join_ndv_used {
                joined.rows
            } else {
                self.fallback_rows.max(relation.rows)
            }),
            fallback_rows: self
                .fallback_rows
                .saturating_add(self.fallback_rows.max(relation.rows)),
            distribution_rows: self
                .distribution_rows
                .saturating_add(self.distribution_rows.max(relation.rows)),
            bytes: self
                .bytes
                .saturating_add(self.bytes.max(relation.bytes.unwrap_or(u64::MAX))),
        }
    }
}

/// Estimate an inner equijoin for join-order comparison. Exact/current source
/// NDVs enable a uniform-key heuristic; missing keys retain the previous
/// max-input fallback. This estimate is not used for broadcast admission.
fn estimate_join(left: &Estimate, right: &Estimate, condition: &Expr) -> Estimate {
    let pairs = equality_columns(condition).unwrap_or_default();
    let mut denominator = 0u64;
    for (left_column, right_column) in &pairs {
        let (left_ndv, right_ndv) = if left.column_ndv.contains_key(left_column) {
            (
                left.column_ndv.get(left_column),
                right.column_ndv.get(right_column),
            )
        } else {
            (
                left.column_ndv.get(right_column),
                right.column_ndv.get(left_column),
            )
        };
        if let (Some(left_ndv), Some(right_ndv)) = (left_ndv, right_ndv) {
            denominator = denominator.max((*left_ndv).max(*right_ndv));
        }
    }
    let rows = if denominator > 0 {
        scaled_join_rows(left.rows, right.rows, denominator)
    } else {
        left.rows.max(right.rows)
    };
    let mut column_ndv = left
        .column_ndv
        .iter()
        .chain(right.column_ndv.iter())
        .map(|(column, ndv)| (column.clone(), (*ndv).min(rows)))
        .collect::<HashMap<_, _>>();
    for (left_column, right_column) in pairs {
        let (left_key, right_key) = if left.column_ndv.contains_key(&left_column) {
            (&left_column, &right_column)
        } else {
            (&right_column, &left_column)
        };
        if let (Some(left_ndv), Some(right_ndv)) = (
            left.column_ndv.get(left_key),
            right.column_ndv.get(right_key),
        ) {
            let joined_ndv = (*left_ndv).min(*right_ndv).min(rows);
            column_ndv.insert(left_key.clone(), joined_ndv);
            column_ndv.insert(right_key.clone(), joined_ndv);
        }
    }
    Estimate {
        rows,
        bytes: match (left.bytes, right.bytes) {
            (Some(left_bytes), Some(right_bytes)) => Some(left_bytes.max(right_bytes)),
            _ => None,
        },
        alias: "__join".into(),
        columns: left.columns.iter().chain(&right.columns).cloned().collect(),
        column_ndv,
        join_ndv_used: denominator > 0,
    }
}

fn scaled_join_rows(left: u64, right: u64, denominator: u64) -> u64 {
    if left == 0 || right == 0 || denominator == 0 {
        return 0;
    }
    let estimate = (left as f64 * right as f64 / denominator as f64).ceil();
    if !estimate.is_finite() || estimate >= u64::MAX as f64 {
        u64::MAX
    } else {
        (estimate as u64).max(1)
    }
}

/// Factor an identical cross-input equality out of every branch of an OR
/// filter above a two-scan Cartesian join. The residual OR remains a filter;
/// this never assumes anything about its selectivity or other predicates.
fn factor_common_cross_equality(
    input: &LogicalPlan,
    predicate: &Expr,
) -> Option<(LogicalPlan, Option<Expr>)> {
    let LogicalPlan::Join {
        left,
        right,
        join_type: JoinType::Cross,
        condition: None,
        using_columns: None,
        ..
    } = input
    else {
        return None;
    };
    let scan_alias = |plan: &LogicalPlan| match plan {
        LogicalPlan::Scan { table, alias, .. } => Some(
            alias
                .clone()
                .unwrap_or_else(|| table.rsplit('.').next().unwrap_or(table).to_owned()),
        ),
        _ => None,
    };
    let left_alias = scan_alias(left)?;
    let right_alias = scan_alias(right)?;
    if left_alias == right_alias {
        return None;
    }

    fn split_or<'a>(expression: &'a Expr, output: &mut Vec<&'a Expr>) {
        if let Expr::Or(left, right) = expression {
            split_or(left, output);
            split_or(right, output);
        } else {
            output.push(expression);
        }
    }
    fn split_and<'a>(expression: &'a Expr, output: &mut Vec<&'a Expr>) {
        if let Expr::And(left, right) = expression {
            split_and(left, output);
            split_and(right, output);
        } else {
            output.push(expression);
        }
    }
    fn cross_equality(
        expression: &Expr,
        left_alias: &str,
        right_alias: &str,
    ) -> Option<((String, String), Expr)> {
        let Expr::BinaryOp {
            left,
            op: BinaryOp::Eq,
            right,
        } = expression
        else {
            return None;
        };
        let (Expr::Column(left_column), Expr::Column(right_column)) =
            (left.as_ref(), right.as_ref())
        else {
            return None;
        };
        let (left_owner, _) = left_column.split_once('.')?;
        let (right_owner, _) = right_column.split_once('.')?;
        if left_owner == left_alias && right_owner == right_alias {
            Some((
                (left_column.clone(), right_column.clone()),
                expression.clone(),
            ))
        } else if left_owner == right_alias && right_owner == left_alias {
            Some((
                (right_column.clone(), left_column.clone()),
                expression.clone(),
            ))
        } else {
            None
        }
    }
    fn combine_and(mut expressions: Vec<Expr>) -> Option<Expr> {
        let first = expressions.pop()?;
        Some(expressions.into_iter().rev().fold(first, |right, left| {
            Expr::And(Box::new(left), Box::new(right))
        }))
    }
    fn combine_or(mut expressions: Vec<Expr>) -> Option<Expr> {
        let first = expressions.pop()?;
        Some(expressions.into_iter().rev().fold(first, |right, left| {
            Expr::Or(Box::new(left), Box::new(right))
        }))
    }

    let mut disjuncts = Vec::new();
    split_or(predicate, &mut disjuncts);
    if disjuncts.len() < 2 {
        return None;
    }
    let branch_terms = disjuncts
        .iter()
        .map(|branch| {
            let mut terms = Vec::new();
            split_and(branch, &mut terms);
            terms
        })
        .collect::<Vec<_>>();
    let mut common = Vec::<((String, String), Expr)>::new();
    let mut seen = HashSet::new();
    for term in &branch_terms[0] {
        let Some((key, equality)) = cross_equality(term, &left_alias, &right_alias) else {
            continue;
        };
        if seen.insert(key.clone())
            && branch_terms[1..].iter().all(|terms| {
                terms.iter().any(|candidate| {
                    cross_equality(candidate, &left_alias, &right_alias)
                        .is_some_and(|(candidate_key, _)| candidate_key == key)
                })
            })
        {
            common.push((key, equality));
        }
    }
    if common.is_empty() {
        return None;
    }

    let common_keys = common
        .iter()
        .map(|(key, _)| key.clone())
        .collect::<HashSet<_>>();
    let mut residual_branches = Vec::with_capacity(branch_terms.len());
    for terms in branch_terms {
        let mut removed = HashSet::new();
        let remaining = terms
            .into_iter()
            .filter(|term| {
                let Some((key, _)) = cross_equality(term, &left_alias, &right_alias) else {
                    return true;
                };
                !common_keys.contains(&key) || !removed.insert(key)
            })
            .cloned()
            .collect::<Vec<_>>();
        if remaining.is_empty() {
            residual_branches.clear();
            break;
        }
        residual_branches.push(combine_and(remaining)?);
    }

    let condition = orient_condition(
        &combine_and(common.into_iter().map(|(_, equality)| equality).collect())?,
        &[left_alias.as_str()],
        &[right_alias.as_str()],
    )?;
    let join = LogicalPlan::Join {
        left: left.clone(),
        right: right.clone(),
        join_type: JoinType::Inner,
        condition: Some(condition),
        using_columns: None,
        assert_single_match: false,
        distribution: JoinDistribution::Partitioned,
    };
    let residual = if residual_branches.is_empty() {
        None
    } else {
        combine_or(residual_branches)
    };
    Some((join, residual))
}

fn equality_columns(condition: &Expr) -> Option<Vec<(String, String)>> {
    fn visit(expression: &Expr, pairs: &mut Vec<(String, String)>) -> Option<()> {
        match expression {
            Expr::And(left, right) => {
                visit(left, pairs)?;
                visit(right, pairs)?;
            }
            Expr::BinaryOp {
                left,
                op: BinaryOp::Eq,
                right,
            } => {
                let (Expr::Column(left), Expr::Column(right)) = (left.as_ref(), right.as_ref())
                else {
                    return None;
                };
                pairs.push((left.clone(), right.clone()));
            }
            _ => return None,
        }
        Some(())
    }
    let mut pairs = Vec::new();
    visit(condition, &mut pairs)?;
    (!pairs.is_empty()).then_some(pairs)
}

fn build_inner_join(
    left: LogicalPlan,
    right: LogicalPlan,
    condition: &Expr,
    left_alias: &str,
    right_alias: &str,
    left_estimate: &Estimate,
    right_estimate: &Estimate,
) -> Option<LogicalPlan> {
    let condition = orient_condition(condition, &[left_alias], &[right_alias])?;
    Some(LogicalPlan::Join {
        left: Box::new(left),
        right: Box::new(right),
        join_type: JoinType::Inner,
        condition: Some(condition),
        assert_single_match: false,
        using_columns: None,
        distribution: join_distribution(JoinType::Inner, Some(left_estimate), Some(right_estimate)),
    })
}

fn condition_alias_pair(condition: &Expr) -> Option<(String, String)> {
    let mut aliases = Vec::new();
    fn visit(expr: &Expr, aliases: &mut Vec<String>) -> Option<()> {
        match expr {
            Expr::And(left, right) => {
                visit(left, aliases)?;
                visit(right, aliases)?;
            }
            Expr::BinaryOp {
                left,
                op: BinaryOp::Eq,
                right,
            } => {
                let (Expr::Column(left), Expr::Column(right)) = (left.as_ref(), right.as_ref())
                else {
                    return None;
                };
                let left = left.split_once('.')?.0.to_owned();
                let right = right.split_once('.')?.0.to_owned();
                aliases.push(left);
                aliases.push(right);
            }
            _ => return None,
        }
        Some(())
    }
    visit(condition, &mut aliases)?;
    aliases.sort();
    aliases.dedup();
    (aliases.len() == 2).then(|| (aliases[0].clone(), aliases[1].clone()))
}

fn edge_is_between(edge: &(String, String), left: &str, right: &str) -> bool {
    (edge.0 == left && edge.1 == right) || (edge.0 == right && edge.1 == left)
}

fn orient_condition(condition: &Expr, left: &[&str], right: &[&str]) -> Option<Expr> {
    let belongs = |column: &str, group: &[&str]| {
        column
            .split_once('.')
            .is_some_and(|(alias, _)| group.contains(&alias))
    };
    match condition {
        Expr::And(first, second) => Some(Expr::And(
            Box::new(orient_condition(first, left, right)?),
            Box::new(orient_condition(second, left, right)?),
        )),
        Expr::BinaryOp {
            left: first,
            op: BinaryOp::Eq,
            right: second,
        } => {
            let (Expr::Column(first), Expr::Column(second)) = (first.as_ref(), second.as_ref())
            else {
                return None;
            };
            if belongs(first, left) && belongs(second, right) {
                Some(condition.clone())
            } else if belongs(first, right) && belongs(second, left) {
                Some(Expr::BinaryOp {
                    left: Box::new(Expr::Column(second.clone())),
                    op: BinaryOp::Eq,
                    right: Box::new(Expr::Column(first.clone())),
                })
            } else {
                None
            }
        }
        _ => None,
    }
}

fn reverse_keys(condition: &Expr, left_alias: &str, right_alias: &str) -> Option<Expr> {
    match condition {
        Expr::BinaryOp {
            left,
            op: BinaryOp::Eq,
            right,
        } => {
            let (Expr::Column(a), Expr::Column(b)) = (left.as_ref(), right.as_ref()) else {
                return None;
            };
            if !a.starts_with(&format!("{left_alias}."))
                || !b.starts_with(&format!("{right_alias}."))
            {
                return None;
            }
            Some(Expr::BinaryOp {
                left: right.clone(),
                op: BinaryOp::Eq,
                right: left.clone(),
            })
        }
        Expr::And(left, right) => Some(Expr::And(
            Box::new(reverse_keys(left, left_alias, right_alias)?),
            Box::new(reverse_keys(right, left_alias, right_alias)?),
        )),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::datatypes::DataType;
    use arrow::datatypes::Schema;
    use kaveon_core::{
        AccessPattern, CatalogProvider, ColumnStatistics, HllSketch, KllSketch, MemoryCatalog,
        NumericHistogram, ResolvedTable, SourceVersion, SourceVersionKind, StatisticsDepth,
        StorageType, TableId, TableMeta,
    };
    use kaveon_sql::logical_plan::sql_to_logical_plan;
    use std::{fs, path::PathBuf};
    fn stats(table: &str) -> Option<RelationStatistics> {
        Some(RelationStatistics::exact_with_bytes(
            if table == "small" { 10 } else { 10_000 },
            vec!["id".into(), "value".into()],
            if table == "small" { 1_000 } else { 1_000_000 },
        ))
    }

    fn typed_join_catalog(left_key_type: DataType, right_key_type: DataType) -> CatalogManager {
        typed_join_catalog_with_duplicate_customer_key(left_key_type, right_key_type, false)
    }

    fn typed_join_catalog_with_duplicate_customer_key(
        left_key_type: DataType,
        right_key_type: DataType,
        duplicate_customer_key: bool,
    ) -> CatalogManager {
        let storage = StorageType::Local {
            base_path: PathBuf::new(),
        };
        let mut provider = MemoryCatalog::new("lake", storage).with_schema("public");
        for (name, key_type) in [("events", left_key_type), ("customers", right_key_type)] {
            let mut fields = vec![arrow::datatypes::Field::new(
                "customer_id",
                key_type.clone(),
                true,
            )];
            if name == "customers" && duplicate_customer_key {
                fields.push(arrow::datatypes::Field::new("customer_id", key_type, true));
            }
            provider
                .register_table(
                    "public",
                    TableMeta {
                        name: name.to_owned(),
                        arrow_schema: Arc::new(Schema::new(fields)),
                        location: format!("{name}.parquet"),
                        access: AccessPattern::Shortcut,
                        format: DataFormat::Parquet,
                    },
                )
                .unwrap();
        }
        let mut catalog = CatalogManager::new("lake", "public");
        catalog.register_catalog(Box::new(provider));
        catalog
    }

    fn selective_equi_join() -> LogicalPlan {
        selective_equi_join_with_filter_column("c.customer_id")
    }

    fn selective_equi_join_with_filter_column(filter_column: &str) -> LogicalPlan {
        let left = LogicalPlan::Scan {
            table: "lake.public.events".to_owned(),
            alias: Some("e".to_owned()),
            columns: None,
        };
        let right = LogicalPlan::Filter {
            input: Box::new(LogicalPlan::Scan {
                table: "lake.public.customers".to_owned(),
                alias: Some("c".to_owned()),
                columns: None,
            }),
            predicate: Expr::BinaryOp {
                left: Box::new(Expr::Column(filter_column.to_owned())),
                op: BinaryOp::Lt,
                right: Box::new(Expr::Literal(ScalarValue::Int64(1_000))),
            },
        };
        LogicalPlan::Join {
            left: Box::new(left),
            right: Box::new(right),
            join_type: JoinType::Inner,
            condition: Some(Expr::BinaryOp {
                left: Box::new(Expr::Column("c.customer_id".to_owned())),
                op: BinaryOp::Eq,
                right: Box::new(Expr::Column("e.customer_id".to_owned())),
            }),
            assert_single_match: false,
            using_columns: None,
            distribution: JoinDistribution::Partitioned,
        }
    }

    #[test]
    fn range_predicate_crosses_inner_equi_join_only_for_identical_key_types() {
        let catalog = typed_join_catalog(DataType::Int64, DataType::Int64);
        let optimized = propagate_typed_range_filters(selective_equi_join(), &catalog);
        let debug_plan = format!("{optimized:?}");
        let LogicalPlan::Join { left, right, .. } = optimized else {
            panic!("expected inner join")
        };
        assert!(
            matches!(
                *left,
                LogicalPlan::Filter { ref predicate, .. }
                    if predicate == &Expr::BinaryOp {
                    left: Box::new(Expr::Column("e.customer_id".to_owned())),
                        op: BinaryOp::Lt,
                        right: Box::new(Expr::Literal(ScalarValue::Int64(1_000))),
                    }
            ),
            "optimized plan: {debug_plan}"
        );
        assert!(matches!(*right, LogicalPlan::Filter { .. }));
    }

    #[test]
    fn range_predicate_crosses_actual_unqualified_bound_scan_filter_after_pushdown() {
        let catalog = typed_join_catalog(DataType::Int64, DataType::Int64);
        let bound = selective_equi_join_with_filter_column("customer_id");
        let optimized = optimize_join_builds(bound, &catalog);
        let debug_plan = format!("{optimized:?}");
        let LogicalPlan::Join { left, right, .. } = optimized else {
            panic!("expected inner join")
        };
        assert!(
            matches!(
                *left,
                LogicalPlan::Filter { ref predicate, .. }
                    if predicate == &Expr::BinaryOp {
                        left: Box::new(Expr::Column("customer_id".to_owned())),
                        op: BinaryOp::Lt,
                        right: Box::new(Expr::Literal(ScalarValue::Int64(1_000))),
                    }
            ),
            "optimized plan: {debug_plan}"
        );
        assert!(matches!(*right, LogicalPlan::Filter { .. }));
    }

    #[test]
    fn range_predicate_does_not_cross_mismatched_key_types_or_outer_joins() {
        let mismatched = typed_join_catalog(DataType::Int64, DataType::Utf8);
        let optimized = propagate_typed_range_filters(selective_equi_join(), &mismatched);
        let LogicalPlan::Join { left, .. } = optimized else {
            panic!("expected inner join")
        };
        assert!(matches!(*left, LogicalPlan::Scan { .. }));

        let ambiguous =
            typed_join_catalog_with_duplicate_customer_key(DataType::Int64, DataType::Int64, true);
        let pushed =
            crate::rules::push_filter_down(selective_equi_join_with_filter_column("customer_id"));
        let optimized = propagate_typed_range_filters(pushed, &ambiguous);
        let LogicalPlan::Join { left, .. } = optimized else {
            panic!("expected inner join")
        };
        assert!(matches!(*left, LogicalPlan::Scan { .. }));

        let catalog = typed_join_catalog(DataType::Int64, DataType::Int64);
        let LogicalPlan::Join {
            left,
            right,
            condition,
            assert_single_match,
            using_columns,
            distribution,
            ..
        } = selective_equi_join()
        else {
            unreachable!()
        };
        let outer = LogicalPlan::Join {
            left,
            right,
            join_type: JoinType::Left,
            condition,
            assert_single_match,
            using_columns,
            distribution,
        };
        let optimized = propagate_typed_range_filters(outer, &catalog);
        let LogicalPlan::Join { left, .. } = optimized else {
            panic!("expected left join")
        };
        assert!(matches!(*left, LogicalPlan::Scan { .. }));
    }

    #[test]
    fn reads_exact_schema_and_row_count_from_an_iceberg_snapshot() {
        let root =
            std::env::temp_dir().join(format!("kaveon-optim-iceberg-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let metadata = root.join("v2.metadata.json");
        fs::write(
            &metadata,
            serde_json::json!({
                "format-version": 2,
                "location": root.to_string_lossy(),
                "current-snapshot-id": -1,
                "current-schema-id": 1,
                "schemas": [{
                    "type": "struct",
                    "schema-id": 1,
                    "fields": [{"id": 1, "name": "id", "required": true, "type": "long"}]
                }],
                "snapshots": []
            })
            .to_string(),
        )
        .unwrap();
        let resolved = ResolvedTable {
            catalog: "lake".into(),
            schema: "s".into(),
            table: std::sync::Arc::new(TableMeta {
                name: "ice".into(),
                arrow_schema: std::sync::Arc::new(Schema::new(vec![arrow::datatypes::Field::new(
                    "id",
                    arrow::datatypes::DataType::Int64,
                    false,
                )])),
                location: metadata.to_string_lossy().into_owned(),
                access: AccessPattern::Shortcut,
                format: DataFormat::Iceberg,
            }),
            storage: StorageType::Local {
                base_path: PathBuf::new(),
            },
        };
        let statistics = relation_statistics(&resolved).expect("Iceberg metadata is readable");
        assert_eq!(statistics.rows, 0);
        assert_eq!(statistics.columns, vec!["id"]);
        assert_eq!(statistics.bytes_hint, Some(0));
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn puts_smaller_input_on_build_side_and_preserves_star_column_order() {
        let plan = sql_to_logical_plan("SELECT * FROM small s JOIN big b ON s.id=b.id").unwrap();
        let plan = optimize_with_statistics(plan, &mut stats);
        let LogicalPlan::Project { input, columns } = plan else {
            panic!("restoring projection missing")
        };
        assert_eq!(
            columns
                .iter()
                .map(|expr| match expr {
                    Expr::Alias { name, .. } => name.as_str(),
                    _ => panic!("qualified alias missing"),
                })
                .collect::<Vec<_>>(),
            vec!["s.id", "s.value", "b.id", "b.value"]
        );
        let LogicalPlan::Join {
            right,
            condition,
            distribution,
            ..
        } = *input
        else {
            panic!("join missing")
        };
        assert!(matches!(*right,LogicalPlan::Scan {table,..} if table=="small"));
        assert!(format!("{condition:?}").contains("left: Column(\"b.id\")"));
        assert_eq!(distribution, JoinDistribution::BroadcastRight);
    }

    #[test]
    fn reorders_a_three_way_chain_to_reduce_the_first_stage_footprint() {
        let plan = sql_to_logical_plan(
            "SELECT * FROM large l JOIN medium m ON l.id=m.id JOIN tiny t ON m.id=t.id",
        )
        .unwrap();
        let optimized = optimize_with_statistics(plan, &mut |table| {
            let (rows, bytes) = match table {
                "large" => (10_000_000, 100_000_000),
                "medium" => (100_000, 10_000_000),
                "tiny" => (10, 1_000),
                _ => return None,
            };
            Some(RelationStatistics::exact_with_bytes(
                rows,
                vec!["id".into()],
                bytes,
            ))
        });
        let LogicalPlan::Project { input, .. } = optimized else {
            panic!("projection missing: {optimized:?}")
        };
        let LogicalPlan::Join { left, right, .. } = *input else {
            panic!("reordered outer join missing")
        };
        assert!(matches!(
            right.as_ref(),
            LogicalPlan::Scan { table, .. } if table == "large"
        ));
        let LogicalPlan::Join { left, right, .. } = *left else {
            panic!("small first-stage join missing")
        };
        assert!(matches!(
            left.as_ref(),
            LogicalPlan::Scan { table, .. } if table == "medium"
        ));
        assert!(matches!(
            right.as_ref(),
            LogicalPlan::Scan { table, .. } if table == "tiny"
        ));
    }

    #[test]
    fn three_way_ndv_reorder_orients_the_small_build_on_the_right() {
        let plan = sql_to_logical_plan(
            "SELECT a.k1, b.k1, b.k2, c.k2 FROM a a JOIN b b ON a.k1=b.k1 JOIN c c ON b.k2=c.k2",
        )
        .unwrap();
        let optimized = optimize_with_statistics(plan, &mut |table| {
            let (rows, columns) = match table {
                "a" => (1_000_000, vec![("k1", 1_000)]),
                "b" => (1_000, vec![("k1", 1_000), ("k2", 1_000)]),
                "c" => (100_000, vec![("k2", 100_000)]),
                _ => return None,
            };
            let mut table_stats = table_statistics(rows);
            table_stats.rows = rows;
            table_stats.bytes = rows.saturating_mul(10);
            table_stats.columns = columns
                .into_iter()
                .map(|(name, ndv)| ColumnStatistics {
                    name: name.into(),
                    data_type: DataType::Int64,
                    null_count: Some(0),
                    min: None,
                    max: None,
                    bounds_exact: false,
                    distinct: None,
                    distinct_exact: Some(ndv),
                    quantiles: None,
                    histogram: None,
                    bytes: None,
                })
                .collect();
            Some(RelationStatistics {
                rows,
                columns: table_stats.column_names(),
                bytes_hint: Some(table_stats.bytes),
                table: Some(Arc::new(table_stats)),
            })
        });

        let LogicalPlan::Project { input, .. } = optimized else {
            panic!("three-way reorder must preserve the requested projection")
        };
        // The parsed SELECT projection wraps the optimizer's projection that
        // restores the original qualified output order after reordering.
        let reordered = match *input {
            LogicalPlan::Project { input, .. } => *input,
            other => other,
        };
        let LogicalPlan::Join { left, right, .. } = reordered else {
            panic!("reordered outer join missing")
        };
        assert!(matches!(
            right.as_ref(),
            LogicalPlan::Scan { table, .. } if table == "a"
        ));
        let LogicalPlan::Join {
            left,
            right,
            condition,
            distribution,
            ..
        } = *left
        else {
            panic!("NDV-favored B-C pair missing")
        };
        assert!(matches!(
            left.as_ref(),
            LogicalPlan::Scan { table, .. } if table == "c"
        ));
        assert!(matches!(
            right.as_ref(),
            LogicalPlan::Scan { table, .. } if table == "b"
        ));
        assert_eq!(distribution, JoinDistribution::BroadcastRight);
        assert_eq!(
            condition,
            Some(Expr::BinaryOp {
                left: Box::new(Expr::Column("c.k2".into())),
                op: BinaryOp::Eq,
                right: Box::new(Expr::Column("b.k2".into())),
            })
        );
    }

    #[test]
    fn join_order_uses_current_per_key_ndv_for_equal_sized_relations() {
        let plan =
            sql_to_logical_plan("SELECT * FROM a a JOIN b b ON a.k=b.k1 JOIN c c ON b.k2=c.k")
                .unwrap();
        let optimized = optimize_with_statistics(plan, &mut |table| {
            let (columns, ndvs) = match table {
                // The a-b key is low-cardinality; the b-c key is unique.
                // Equal source sizes therefore favor joining b-c first.
                "a" => (vec!["k"], vec![1_000]),
                "b" => (vec!["k1", "k2"], vec![1_000, 1_000_000]),
                "c" => (vec!["k"], vec![1_000_000]),
                _ => return None,
            };
            let rows = 1_000_000;
            let mut table_stats = table_statistics(rows);
            table_stats.columns = columns
                .into_iter()
                .zip(ndvs)
                .map(|(name, ndv)| ColumnStatistics {
                    name: name.into(),
                    data_type: DataType::Int64,
                    null_count: Some(0),
                    min: None,
                    max: None,
                    bounds_exact: false,
                    distinct: None,
                    distinct_exact: Some(ndv),
                    quantiles: None,
                    histogram: None,
                    bytes: None,
                })
                .collect();
            table_stats.rows = rows;
            Some(RelationStatistics {
                rows,
                columns: table_stats.column_names(),
                bytes_hint: Some(100_000_000),
                table: Some(Arc::new(table_stats)),
            })
        });

        let LogicalPlan::Project { input, .. } = optimized else {
            panic!("join reorder must preserve the written projection")
        };
        let LogicalPlan::Join { left, right, .. } = *input else {
            panic!("reordered outer join missing")
        };
        assert!(matches!(right.as_ref(), LogicalPlan::Scan { table, .. } if table == "a"));
        let LogicalPlan::Join { left, right, .. } = *left else {
            panic!("NDV-favored first pair missing")
        };
        assert!(matches!(left.as_ref(), LogicalPlan::Scan { table, .. } if table == "b"));
        assert!(matches!(right.as_ref(), LogicalPlan::Scan { table, .. } if table == "c"));
    }

    #[test]
    fn composite_key_cost_uses_conservative_max_ndv_not_independence_product() {
        let mut left = estimate(1_000, Some(100_000));
        left.alias = "l".into();
        left.column_ndv = HashMap::from([("l.k1".into(), 100), ("l.k2".into(), 100)]);
        let mut right = estimate(1_000, Some(100_000));
        right.alias = "r".into();
        right.column_ndv = HashMap::from([("r.k1".into(), 100), ("r.k2".into(), 100)]);
        let condition = Expr::And(
            Box::new(Expr::BinaryOp {
                left: Box::new(Expr::Column("l.k1".into())),
                op: BinaryOp::Eq,
                right: Box::new(Expr::Column("r.k1".into())),
            }),
            Box::new(Expr::BinaryOp {
                left: Box::new(Expr::Column("l.k2".into())),
                op: BinaryOp::Eq,
                right: Box::new(Expr::Column("r.k2".into())),
            }),
        );

        let joined = estimate_join(&left, &right, &condition);
        assert_eq!(joined.rows, 10_000);
        assert!(joined.join_ndv_used);
        // Multiplying both NDVs would guess 100 rows, unjustified without
        // joint statistics or an independence assumption.
    }

    #[test]
    fn ndv_join_cost_does_not_change_broadcast_admission_rows() {
        let mut left = estimate(3_000_000, Some(1_000));
        left.alias = "l".into();
        left.column_ndv.insert("l.k".into(), 1);
        let mut right = estimate(3_000_000, Some(1_000));
        right.alias = "r".into();
        right.column_ndv.insert("r.k".into(), 1);
        let condition = Expr::BinaryOp {
            left: Box::new(Expr::Column("l.k".into())),
            op: BinaryOp::Eq,
            right: Box::new(Expr::Column("r.k".into())),
        };
        let joined = estimate_join(&left, &right, &condition);
        assert!(joined.rows > BROADCAST_BUILD_MAX_ROWS * 4);
        let cost = JoinCost::for_pair(&left, &right, &joined);
        let distribution_probe = Estimate {
            rows: cost.distribution_rows,
            bytes: Some(cost.bytes),
            alias: "__join".into(),
            columns: Vec::new(),
            column_ndv: HashMap::new(),
            join_ndv_used: false,
        };
        let build = estimate(1_000_000, Some(1_000));
        assert_eq!(
            join_distribution(JoinType::Inner, Some(&joined), Some(&build)),
            JoinDistribution::BroadcastRight,
            "test must distinguish the heuristic estimate from the guarded estimate"
        );
        assert_eq!(
            join_distribution(JoinType::Inner, Some(&distribution_probe), Some(&build)),
            JoinDistribution::Partitioned
        );
    }

    #[test]
    fn reorders_a_four_way_chain_with_exact_output_order() {
        let plan = sql_to_logical_plan(
            "SELECT * FROM large l JOIN medium m ON l.id=m.id JOIN tiny t ON m.id=t.id JOIN micro u ON t.id=u.id",
        )
        .unwrap();
        let optimized = optimize_with_statistics(plan, &mut |table| {
            let (rows, bytes) = match table {
                "large" => (10_000_000, 100_000_000),
                "medium" => (100_000, 10_000_000),
                "tiny" => (10, 1_000),
                "micro" => (5, 500),
                _ => return None,
            };
            Some(RelationStatistics::exact_with_bytes(
                rows,
                vec!["id".into()],
                bytes,
            ))
        });
        let LogicalPlan::Project { input, columns } = optimized else {
            panic!("four-way reorder must restore the written projection")
        };
        assert_eq!(columns.len(), 4);
        assert_eq!(
            columns
                .iter()
                .map(|column| match column {
                    Expr::Alias { name, .. } => name.as_str(),
                    _ => panic!("qualified output alias missing"),
                })
                .collect::<Vec<_>>(),
            vec!["l.id", "m.id", "t.id", "u.id"]
        );
        let rendered = format!("{input:?}");
        assert!(rendered.contains("table: \"micro\""));
        assert!(rendered.contains("table: \"tiny\""));
    }

    #[test]
    fn reorders_a_five_way_chain_with_a_connected_left_deep_order() {
        let plan = sql_to_logical_plan(
            "SELECT * FROM large l JOIN medium m ON l.id=m.id JOIN tiny t ON m.id=t.id JOIN micro u ON t.id=u.id JOIN nano n ON u.id=n.id",
        )
        .unwrap();
        let optimized = optimize_with_statistics(plan, &mut |table| {
            let (rows, bytes) = match table {
                "large" => (10_000_000, 100_000_000),
                "medium" => (100_000, 10_000_000),
                "tiny" => (10, 1_000),
                "micro" => (5, 500),
                "nano" => (2, 200),
                _ => return None,
            };
            Some(RelationStatistics::exact_with_bytes(
                rows,
                vec!["id".into()],
                bytes,
            ))
        });
        let LogicalPlan::Project { input, columns } = optimized else {
            panic!("five-way reorder must restore the written projection")
        };
        assert_eq!(columns.len(), 5);
        assert_eq!(
            columns
                .iter()
                .map(|column| match column {
                    Expr::Alias { name, .. } => name.as_str(),
                    _ => panic!("qualified output alias missing"),
                })
                .collect::<Vec<_>>(),
            vec!["l.id", "m.id", "t.id", "u.id", "n.id"]
        );
        let rendered = format!("{input:?}");
        assert!(rendered.contains("table: \"nano\""));
        assert!(rendered.contains("table: \"micro\""));
    }

    #[test]
    fn reorders_a_six_relation_comma_join_with_cyclic_composite_equality_edges() {
        let scan = |table: &str, alias: &str| LogicalPlan::Scan {
            table: table.into(),
            alias: Some(alias.into()),
            columns: None,
        };
        let eq = |left: &str, right: &str| Expr::BinaryOp {
            left: Box::new(Expr::Column(left.into())),
            op: BinaryOp::Eq,
            right: Box::new(Expr::Column(right.into())),
        };
        let and = |left, right| Expr::And(Box::new(left), Box::new(right));
        let join = |left, right, join_type, condition| LogicalPlan::Join {
            left: Box::new(left),
            right: Box::new(right),
            join_type,
            condition,
            using_columns: None,
            assert_single_match: false,
            distribution: JoinDistribution::Partitioned,
        };
        let filtered_part = LogicalPlan::Filter {
            input: Box::new(scan("part", "p")),
            predicate: Expr::Like {
                expr: Box::new(Expr::Column("p.p_name".into())),
                pattern: Box::new(Expr::Literal(ScalarValue::Utf8("%green%".into()))),
                negated: false,
                case_insensitive: false,
            },
        };
        let part_supplier = join(filtered_part, scan("supplier", "s"), JoinType::Cross, None);
        let part_supplier_lineitem = join(
            part_supplier,
            scan("lineitem", "l"),
            JoinType::Inner,
            Some(and(
                eq("s.s_suppkey", "l.l_suppkey"),
                eq("p.p_partkey", "l.l_partkey"),
            )),
        );
        let with_partsupp = join(
            part_supplier_lineitem,
            scan("partsupp", "ps"),
            JoinType::Inner,
            Some(and(
                and(
                    eq("l.l_suppkey", "ps.ps_suppkey"),
                    eq("l.l_partkey", "ps.ps_partkey"),
                ),
                eq("p.p_partkey", "ps.ps_partkey"),
            )),
        );
        let with_orders = join(
            with_partsupp,
            scan("orders", "o"),
            JoinType::Inner,
            Some(eq("l.l_orderkey", "o.o_orderkey")),
        );
        let plan = join(
            with_orders,
            scan("nation", "n"),
            JoinType::Inner,
            Some(eq("s.s_nationkey", "n.n_nationkey")),
        );
        let original = format!("{plan:?}");
        let optimized = optimize_with_statistics(plan, &mut |table| {
            let (rows, bytes, columns) = match table {
                "part" => (2_000, 48_000, vec!["p_partkey"]),
                "supplier" => (100, 7_200, vec!["s_suppkey", "s_nationkey"]),
                "lineitem" => (
                    60_175,
                    1_330_469,
                    vec!["l_orderkey", "l_partkey", "l_suppkey"],
                ),
                "partsupp" => (8_000, 251_210, vec!["ps_partkey", "ps_suppkey"]),
                "orders" => (15_000, 322_570, vec!["o_orderkey"]),
                "nation" => (25, 1_838, vec!["n_nationkey"]),
                _ => return None,
            };
            Some(RelationStatistics::exact_with_bytes(
                rows,
                columns.into_iter().map(str::to_owned).collect(),
                bytes,
            ))
        });
        assert_ne!(
            format!("{optimized:?}"),
            original,
            "join order should change"
        );

        fn inspect(
            plan: &LogicalPlan,
            joins: &mut usize,
            filters: &mut usize,
            equalities: &mut usize,
        ) -> HashSet<String> {
            match plan {
                LogicalPlan::Project { input, .. } => inspect(input, joins, filters, equalities),
                LogicalPlan::Filter { input, predicate } => {
                    assert!(matches!(predicate, Expr::Like { .. }));
                    *filters += 1;
                    inspect(input, joins, filters, equalities)
                }
                LogicalPlan::Scan { table, alias, .. } => {
                    HashSet::from([alias.clone().unwrap_or_else(|| table.clone())])
                }
                LogicalPlan::Join {
                    left,
                    right,
                    join_type: JoinType::Inner,
                    condition: Some(condition),
                    ..
                } => {
                    *joins += 1;
                    fn count_equalities(expression: &Expr) -> usize {
                        match expression {
                            Expr::And(left, right) => {
                                count_equalities(left) + count_equalities(right)
                            }
                            Expr::BinaryOp {
                                op: BinaryOp::Eq, ..
                            } => 1,
                            _ => 0,
                        }
                    }
                    *equalities += count_equalities(condition);
                    let mut aliases = inspect(left, joins, filters, equalities);
                    let right_aliases = inspect(right, joins, filters, equalities);
                    assert!(aliases.is_disjoint(&right_aliases));
                    aliases.extend(right_aliases);
                    aliases
                }
                other => panic!("expected a reordered, fully connected inner-join tree: {other:?}"),
            }
        }

        let mut joins = 0;
        let mut filters = 0;
        let mut equalities = 0;
        assert_eq!(
            inspect(&optimized, &mut joins, &mut filters, &mut equalities),
            HashSet::from(["p", "s", "l", "ps", "o", "n"].map(str::to_owned))
        );
        assert_eq!(joins, 5, "the connected six-relation graph has five joins");
        assert_eq!(
            filters, 1,
            "the scan-local LIKE predicate must be preserved"
        );
        assert_eq!(
            equalities, 7,
            "each original join equality appears exactly once"
        );
    }

    #[test]
    fn tied_cyclic_join_costs_keep_the_written_left_deep_order() {
        let plan = sql_to_logical_plan(
            "SELECT * FROM a x JOIN b y ON x.k=y.k JOIN c z ON y.k=z.k JOIN d w ON z.k=w.k AND x.k=w.k JOIN e v ON w.k=v.k JOIN f u ON v.k=u.k",
        )
        .unwrap();
        let optimized = optimize_with_statistics(plan, &mut |_| {
            Some(RelationStatistics::exact_with_bytes(
                100,
                vec!["k".into()],
                8_000,
            ))
        });

        fn leaf_order(plan: &LogicalPlan, output: &mut Vec<String>) {
            match plan {
                LogicalPlan::Project { input, .. } => leaf_order(input, output),
                LogicalPlan::Join { left, right, .. } => {
                    leaf_order(left, output);
                    leaf_order(right, output);
                }
                LogicalPlan::Scan { alias, table, .. } => {
                    output.push(alias.clone().unwrap_or_else(|| table.clone()));
                }
                other => panic!("expected a scan-only join graph, got {other:?}"),
            }
        }

        let mut actual = Vec::new();
        leaf_order(&optimized, &mut actual);
        assert_eq!(actual, ["x", "y", "z", "w", "v", "u"]);
    }

    #[test]
    fn sum_keeps_written_join_order_for_floating_result_reproducibility() {
        let plan = sql_to_logical_plan(
            "SELECT SUM(x.amount) FROM a x JOIN b y ON x.k=y.k JOIN c z ON y.k=z.k JOIN d w ON z.k=w.k AND x.k=w.k",
        )
        .unwrap();
        let optimized = optimize_with_statistics(plan, &mut |_| {
            Some(RelationStatistics::exact_with_bytes(
                100,
                vec!["k".into(), "amount".into()],
                16_000,
            ))
        });

        fn leaf_order(plan: &LogicalPlan, output: &mut Vec<String>) {
            match plan {
                LogicalPlan::Project { input, .. } => leaf_order(input, output),
                LogicalPlan::Aggregate { input, .. } => leaf_order(input, output),
                LogicalPlan::Join { left, right, .. } => {
                    leaf_order(left, output);
                    leaf_order(right, output);
                }
                LogicalPlan::Scan { alias, table, .. } => {
                    output.push(alias.clone().unwrap_or_else(|| table.clone()));
                }
                other => panic!("expected a scan-only aggregate join graph, got {other:?}"),
            }
        }

        let mut actual = Vec::new();
        leaf_order(&optimized, &mut actual);
        assert_eq!(actual, ["x", "y", "z", "w"]);
    }

    #[test]
    fn factors_common_equality_across_q19_shaped_or_branches() {
        let scan = |table: &str, alias: &str| LogicalPlan::Scan {
            table: table.into(),
            alias: Some(alias.into()),
            columns: None,
        };
        let equality = || Expr::BinaryOp {
            left: Box::new(Expr::Column("p.p_partkey".into())),
            op: BinaryOp::Eq,
            right: Box::new(Expr::Column("l.l_partkey".into())),
        };
        let brand = |value: &str| Expr::BinaryOp {
            left: Box::new(Expr::Column("p.p_brand".into())),
            op: BinaryOp::Eq,
            right: Box::new(Expr::Literal(ScalarValue::Utf8(value.into()))),
        };
        let quantity = |op, value| Expr::BinaryOp {
            left: Box::new(Expr::Column("l.l_quantity".into())),
            op,
            right: Box::new(Expr::Literal(ScalarValue::Int64(value))),
        };
        let branch = |brand_value, low, high| {
            Expr::And(
                Box::new(equality()),
                Box::new(Expr::And(
                    Box::new(brand(brand_value)),
                    Box::new(Expr::And(
                        Box::new(quantity(BinaryOp::Ge, low)),
                        Box::new(quantity(BinaryOp::Le, high)),
                    )),
                )),
            )
        };
        let predicate = Expr::Or(
            Box::new(Expr::Or(
                Box::new(branch("Brand#12", 1, 11)),
                Box::new(branch("Brand#23", 10, 20)),
            )),
            Box::new(branch("Brand#34", 20, 30)),
        );
        let plan = LogicalPlan::Filter {
            input: Box::new(LogicalPlan::Join {
                left: Box::new(scan("lineitem", "l")),
                right: Box::new(scan("part", "p")),
                join_type: JoinType::Cross,
                condition: None,
                using_columns: None,
                assert_single_match: false,
                distribution: JoinDistribution::Partitioned,
            }),
            predicate,
        };
        let optimized = optimize_with_statistics(plan, &mut |table| {
            let columns = match table {
                "lineitem" => vec!["l_partkey", "l_quantity"],
                "part" => vec!["p_partkey", "p_brand"],
                _ => return None,
            };
            Some(RelationStatistics::exact_with_bytes(
                100,
                columns.into_iter().map(str::to_owned).collect(),
                4_000,
            ))
        });
        let LogicalPlan::Filter { input, predicate } = optimized else {
            panic!("branch-specific predicates must remain as a residual filter");
        };
        let LogicalPlan::Join {
            join_type: JoinType::Inner,
            condition: Some(condition),
            ..
        } = *input
        else {
            panic!("the common equality must become an inner join key");
        };
        let Expr::BinaryOp {
            left,
            op: BinaryOp::Eq,
            right,
        } = condition
        else {
            panic!("the extracted join key must remain an equality");
        };
        let columns = [left.as_ref(), right.as_ref()]
            .into_iter()
            .map(|expression| match expression {
                Expr::Column(name) => name.as_str(),
                _ => panic!("the extracted join key must retain qualified columns"),
            })
            .collect::<HashSet<_>>();
        assert_eq!(columns, HashSet::from(["p.p_partkey", "l.l_partkey"]));
        let residual = format!("{predicate:?}");
        for brand in ["Brand#12", "Brand#23", "Brand#34"] {
            assert!(residual.contains(brand));
        }
        assert!(!residual.contains("p_partkey"));
        assert!(!residual.contains("l_partkey"));
    }

    #[test]
    fn does_not_factor_when_an_or_branch_lacks_the_cross_equality() {
        let equality = Expr::BinaryOp {
            left: Box::new(Expr::Column("p.p_partkey".into())),
            op: BinaryOp::Eq,
            right: Box::new(Expr::Column("l.l_partkey".into())),
        };
        let plan = LogicalPlan::Filter {
            input: Box::new(LogicalPlan::Join {
                left: Box::new(LogicalPlan::Scan {
                    table: "lineitem".into(),
                    alias: Some("l".into()),
                    columns: None,
                }),
                right: Box::new(LogicalPlan::Scan {
                    table: "part".into(),
                    alias: Some("p".into()),
                    columns: None,
                }),
                join_type: JoinType::Cross,
                condition: None,
                using_columns: None,
                assert_single_match: false,
                distribution: JoinDistribution::Partitioned,
            }),
            predicate: Expr::Or(
                Box::new(Expr::And(
                    Box::new(equality),
                    Box::new(Expr::Literal(ScalarValue::Bool(true))),
                )),
                Box::new(Expr::Literal(ScalarValue::Bool(false))),
            ),
        };
        let optimized = optimize_with_statistics(plan, &mut |_| None);
        let LogicalPlan::Filter { input, .. } = optimized else {
            panic!("unsupported OR shapes must retain their filter");
        };
        assert!(matches!(
            input.as_ref(),
            LogicalPlan::Join {
                join_type: JoinType::Cross,
                condition: None,
                ..
            }
        ));
    }

    #[test]
    fn subset_dp_finds_lower_cost_bushy_tree_and_preserves_orientation_and_outputs() {
        let sql = "SELECT * FROM a a JOIN b b ON a.id=b.a_id JOIN c c ON b.c_id=c.b_id JOIN d d ON c.id=d.c_id";
        let plan = sql_to_logical_plan(sql).unwrap();
        let make_stats = |table: &str| -> Option<RelationStatistics> {
            let (rows, columns) = match table {
                "a" => (1_000, vec![("id", 1_000)]),
                "b" => (1_000_000, vec![("a_id", 1_000_000), ("c_id", 100_000)]),
                "c" => (1_000_000, vec![("b_id", 100_000), ("id", 1_000_000)]),
                "d" => (1_000, vec![("c_id", 1_000)]),
                _ => return None,
            };
            let mut table_stats = table_statistics(1);
            table_stats.rows = rows;
            table_stats.bytes = rows.saturating_mul(10);
            table_stats.columns = columns
                .into_iter()
                .map(|(name, ndv)| ColumnStatistics {
                    name: name.into(),
                    data_type: DataType::Int64,
                    null_count: Some(0),
                    min: None,
                    max: None,
                    bounds_exact: false,
                    distinct: None,
                    distinct_exact: Some(ndv),
                    quantiles: None,
                    histogram: None,
                    bytes: None,
                })
                .collect();
            Some(RelationStatistics {
                rows,
                columns: table_stats.column_names(),
                bytes_hint: Some(table_stats.bytes),
                table: Some(Arc::new(table_stats)),
            })
        };
        let optimized = optimize_with_statistics(plan.clone(), &mut |table| make_stats(table));
        let LogicalPlan::Project { input, columns } = &optimized else {
            panic!("bushy reordering must restore the original projection")
        };
        assert_eq!(
            columns
                .iter()
                .map(|column| match column {
                    Expr::Alias { name, .. } => name.as_str(),
                    _ => panic!("qualified output alias missing"),
                })
                .collect::<Vec<_>>(),
            vec!["a.id", "b.a_id", "b.c_id", "c.b_id", "c.id", "d.c_id"]
        );
        let join_tree = match input.as_ref() {
            LogicalPlan::Project { input, .. } => input.as_ref(),
            other => other,
        };
        let LogicalPlan::Join { left, right, .. } = join_tree else {
            panic!("root join missing")
        };
        assert!(
            matches!(left.as_ref(), LogicalPlan::Join { .. })
                && matches!(right.as_ref(), LogicalPlan::Join { .. }),
            "the winning tree should join both ends before combining them: {input:?}"
        );
        fn assert_oriented(plan: &LogicalPlan) -> HashSet<String> {
            match plan {
                LogicalPlan::Scan { table, alias, .. } => {
                    HashSet::from([alias.clone().unwrap_or_else(|| table.clone())])
                }
                LogicalPlan::Join {
                    left,
                    right,
                    condition: Some(condition),
                    ..
                } => {
                    let left_aliases = assert_oriented(left);
                    let right_aliases = assert_oriented(right);
                    fn check(
                        expr: &Expr,
                        left_aliases: &HashSet<String>,
                        right_aliases: &HashSet<String>,
                    ) {
                        match expr {
                            Expr::And(a, b) => {
                                check(a, left_aliases, right_aliases);
                                check(b, left_aliases, right_aliases);
                            }
                            Expr::BinaryOp {
                                left: a,
                                op: BinaryOp::Eq,
                                right: b,
                            } => {
                                let (Expr::Column(a), Expr::Column(b)) = (a.as_ref(), b.as_ref())
                                else {
                                    panic!("qualified equality expected")
                                };
                                let a = a.split_once('.').unwrap().0;
                                let b = b.split_once('.').unwrap().0;
                                assert!(left_aliases.contains(a));
                                assert!(right_aliases.contains(b));
                            }
                            other => panic!("unexpected join predicate: {other:?}"),
                        }
                    }
                    check(condition, &left_aliases, &right_aliases);
                    left_aliases.union(&right_aliases).cloned().collect()
                }
                other => panic!("expected scan or join below the output project: {other:?}"),
            }
        }
        assert_eq!(
            assert_oriented(join_tree),
            HashSet::from(["a", "b", "c", "d"].map(str::to_owned))
        );
        fn contains_broadcast(plan: &LogicalPlan) -> bool {
            match plan {
                LogicalPlan::Join {
                    left,
                    right,
                    distribution,
                    ..
                } => {
                    *distribution == JoinDistribution::BroadcastRight
                        || contains_broadcast(left)
                        || contains_broadcast(right)
                }
                _ => false,
            }
        }
        assert!(
            contains_broadcast(join_tree),
            "the cheaper exact source must be oriented as the build side when safe"
        );

        fn cost(
            plan: &LogicalPlan,
            stats: &mut impl FnMut(&str) -> Option<RelationStatistics>,
        ) -> (u64, Estimate) {
            match plan {
                LogicalPlan::Project { input, .. } => cost(input, stats),
                LogicalPlan::Scan { .. } => (0, relation(plan, stats).unwrap()),
                LogicalPlan::Join {
                    left,
                    right,
                    condition: Some(condition),
                    ..
                } => {
                    let (left_cost, left_estimate) = cost(left, stats);
                    let (right_cost, right_estimate) = cost(right, stats);
                    let joined = estimate_join(&left_estimate, &right_estimate, condition);
                    (
                        left_cost
                            .saturating_add(right_cost)
                            .saturating_add(joined.rows),
                        joined,
                    )
                }
                other => panic!("unsupported node in cost fixture: {other:?}"),
            }
        }
        let bushy_cost = cost(&optimized, &mut |table| make_stats(table)).0;
        let input = match plan {
            LogicalPlan::Project { input, .. } => *input,
            other => other,
        };
        let LogicalPlan::Join {
            left,
            right,
            join_type,
            condition,
            using_columns,
            ..
        } = input
        else {
            panic!("expected join")
        };
        let best_left_deep = reorder_left_deep_inner(
            *left,
            *right,
            join_type,
            condition.as_ref(),
            using_columns.as_ref(),
            &mut |table| make_stats(table),
        )
        .expect("left-deep baseline must be available");
        let left_deep_cost = cost(&best_left_deep, &mut |table| make_stats(table)).0;
        assert!(
            bushy_cost < left_deep_cost,
            "subset DP cost {bushy_cost} must beat the exhaustive left-deep baseline {left_deep_cost}"
        );
    }

    #[test]
    fn bushy_subset_rewrite_fails_closed_without_exact_stats_or_for_non_tree_shape() {
        for sql in [
            "SELECT * FROM a a JOIN b b ON a.id=b.id JOIN c c ON b.id=c.id JOIN d d ON c.id=d.id",
            // Three edges over four aliases is disconnected when the first
            // three form a cycle; it is not a safe connected join tree.
            "SELECT * FROM a a JOIN b b ON a.id=b.id JOIN c c ON b.id=c.id JOIN d d ON a.id=c.id",
            "SELECT * FROM a a JOIN b b ON a.id=b.id JOIN c c ON b.id=c.id JOIN (SELECT id FROM d) d ON c.id=d.id",
        ] {
            let plan = sql_to_logical_plan(sql).unwrap();
            let input = match plan {
                LogicalPlan::Project { input, .. } => *input,
                other => other,
            };
            let LogicalPlan::Join {
                left,
                right,
                join_type,
                condition,
                using_columns,
                ..
            } = input
            else {
                panic!("expected join")
            };
            let mut lookup = |table: &str| {
                if (table == "d" && sql.contains("SELECT id FROM d"))
                    || (table == "c" && sql.ends_with("c.id=d.id"))
                {
                    return None;
                }
                Some(RelationStatistics::exact_with_bytes(
                    1_000,
                    vec!["id".into()],
                    10_000,
                ))
            };
            assert!(
                reorder_bushy_tree_inner(
                    *left,
                    *right,
                    join_type,
                    condition.as_ref(),
                    using_columns.as_ref(),
                    false,
                    &mut lookup,
                )
                .is_none(),
                "unsupported shape must preserve fallback: {sql}"
            );
        }
    }

    #[test]
    fn reorders_seven_and_eight_way_chains_without_changing_output_order() {
        for (sql, expected_columns) in [
            (
                "SELECT * FROM a a JOIN b b ON a.id=b.id JOIN c c ON b.id=c.id JOIN d d ON c.id=d.id JOIN e e ON d.id=e.id JOIN f f ON e.id=f.id JOIN g g ON f.id=g.id",
                7,
            ),
            (
                "SELECT * FROM a a JOIN b b ON a.id=b.id JOIN c c ON b.id=c.id JOIN d d ON c.id=d.id JOIN e e ON d.id=e.id JOIN f f ON e.id=f.id JOIN g g ON f.id=g.id JOIN h h ON g.id=h.id",
                8,
            ),
        ] {
            let plan = sql_to_logical_plan(sql).unwrap();
            let optimized = optimize_with_statistics(plan, &mut |table| {
                let rows = match table {
                    "a" => 10_000_000,
                    "b" => 100_000,
                    "c" => 10_000,
                    "d" => 1_000,
                    "e" => 100,
                    "f" => 10,
                    "g" => 5,
                    "h" => 2,
                    _ => return None,
                };
                Some(RelationStatistics::exact_with_bytes(
                    rows,
                    vec!["id".into()],
                    rows.saturating_mul(10),
                ))
            });
            let LogicalPlan::Project { input, columns } = optimized else {
                panic!("bounded reorder must restore the written projection")
            };
            assert_eq!(columns.len(), expected_columns);
            assert_eq!(
                columns
                    .iter()
                    .map(|column| match column {
                        Expr::Alias { name, .. } => name.as_str(),
                        _ => panic!("qualified output alias missing"),
                    })
                    .collect::<Vec<_>>(),
                (b'a'..=b'h')
                    .take(expected_columns)
                    .map(|letter| format!("{}.id", letter as char))
                    .collect::<Vec<_>>()
            );
            // The projection is the observable contract; internal join nodes
            // do not retain the synthetic cost-model alias in their debug form.
            let _ = input;
        }
    }

    #[test]
    fn three_way_reordering_is_fail_closed_for_outer_and_using_joins() {
        for sql in [
            "SELECT * FROM large l LEFT JOIN medium m ON l.id=m.id JOIN tiny t ON m.id=t.id",
            "SELECT * FROM large l JOIN medium m USING (id) JOIN tiny t ON m.id=t.id",
        ] {
            let plan = sql_to_logical_plan(sql).unwrap();
            let before = format!("{plan:?}");
            let after = optimize_with_statistics(plan, &mut |table| {
                Some(RelationStatistics::exact_with_bytes(
                    if table == "tiny" { 10 } else { 10_000 },
                    vec!["id".into()],
                    if table == "tiny" { 1_000 } else { 1_000_000 },
                ))
            });
            // Existing binary build-side optimization may still change an
            // inner child; the three-way associativity rewrite itself must not
            // run for these shapes.
            assert!(!format!("{after:?}").contains("__join"));
            assert!(before.contains("Join"));
        }
    }

    #[test]
    fn chooses_the_narrower_inner_build_when_row_counts_disagree() {
        let plan = sql_to_logical_plan("SELECT * FROM small s JOIN big b ON s.id=b.id").unwrap();
        let optimized = optimize_with_statistics(plan, &mut |table| {
            Some(RelationStatistics::exact_with_bytes(
                if table == "small" { 10 } else { 10_000 },
                vec!["id".into(), "value".into()],
                if table == "small" {
                    512 * 1024 * 1024
                } else {
                    8 * 1024 * 1024
                },
            ))
        });
        let LogicalPlan::Join {
            right,
            distribution,
            ..
        } = optimized
        else {
            panic!("join missing: {optimized:?}")
        };
        assert!(matches!(*right, LogicalPlan::Scan { ref table, .. } if table == "big"));
        assert_eq!(distribution, JoinDistribution::Partitioned);
    }

    #[test]
    fn preserves_using_join_metadata_when_statistics_do_not_reorder() {
        let plan = sql_to_logical_plan("SELECT * FROM left_table l JOIN right_table r USING (id)")
            .unwrap();
        let optimized = optimize_with_statistics(plan, &mut |_| {
            Some(RelationStatistics::exact(
                1_000,
                vec!["id".into(), "value".into()],
            ))
        });
        let LogicalPlan::Project { input, .. } = optimized else {
            panic!("USING projection missing")
        };
        let LogicalPlan::Join { using_columns, .. } = *input else {
            panic!("USING join missing")
        };
        assert_eq!(using_columns, Some(vec!["id".to_owned()]));
    }

    #[test]
    fn keeps_exact_stats_through_a_simple_projected_subquery() {
        let plan = sql_to_logical_plan(
            "SELECT * FROM big b JOIN (SELECT id, value FROM small) s ON b.id=s.id",
        )
        .unwrap();
        let optimized = optimize_with_statistics(plan, &mut stats);
        let LogicalPlan::Join { distribution, .. } = optimized else {
            panic!("join missing: {optimized:?}")
        };
        assert_eq!(distribution, JoinDistribution::BroadcastRight);
    }

    #[test]
    fn keeps_exact_stats_through_a_sorted_subquery() {
        let plan = sql_to_logical_plan(
            "SELECT * FROM big b JOIN (SELECT id, value FROM small ORDER BY id) s ON b.id=s.id",
        )
        .unwrap();
        let optimized = optimize_with_statistics(plan, &mut stats);
        let LogicalPlan::Join { distribution, .. } = optimized else {
            panic!("join missing: {optimized:?}")
        };
        assert_eq!(distribution, JoinDistribution::BroadcastRight);
    }

    #[test]
    fn keeps_upper_bound_through_a_distinct_subquery() {
        let plan = sql_to_logical_plan(
            "SELECT * FROM big b JOIN (SELECT DISTINCT id FROM small) s ON b.id=s.id",
        )
        .unwrap();
        let optimized = optimize_with_statistics(plan, &mut stats);
        let LogicalPlan::Join { distribution, .. } = optimized else {
            panic!("join missing: {optimized:?}")
        };
        assert_eq!(distribution, JoinDistribution::BroadcastRight);
    }

    #[test]
    fn keeps_a_limit_bound_through_a_filter_on_a_derived_subquery() {
        let plan = sql_to_logical_plan(
            "SELECT * FROM big b JOIN (SELECT id, value FROM small LIMIT 1000) s ON b.id=s.id WHERE s.id > 5",
        )
        .unwrap();
        let optimized = optimize_with_statistics(plan, &mut stats);
        let LogicalPlan::Filter { input, .. } = optimized else {
            panic!("outer filter missing: {optimized:?}")
        };
        let LogicalPlan::Join { distribution, .. } = *input else {
            panic!("join missing")
        };
        assert_eq!(distribution, JoinDistribution::BroadcastRight);
    }

    #[test]
    fn bounds_exact_stats_through_an_offset_subquery() {
        let plan = sql_to_logical_plan(
            "SELECT * FROM big b JOIN (SELECT id, value FROM small OFFSET 5) s ON b.id=s.id",
        )
        .unwrap();
        let optimized = optimize_with_statistics(plan, &mut stats);
        let LogicalPlan::Join { distribution, .. } = optimized else {
            panic!("join missing")
        };
        assert_eq!(distribution, JoinDistribution::BroadcastRight);
    }

    #[test]
    fn keeps_nonzero_byte_upper_bound_through_a_small_limit() {
        let plan = sql_to_logical_plan("SELECT id FROM small LIMIT 1").unwrap();
        let estimate = relation(&plan, &mut |_| {
            Some(RelationStatistics::exact_with_bytes(
                3,
                vec!["id".into()],
                2,
            ))
        })
        .expect("limited scan should retain exact source statistics");

        assert_eq!(estimate.rows, 1);
        // A non-empty limited relation must not become a zero-byte build just
        // because integer division rounded the proportional estimate down.
        assert_eq!(estimate.bytes, Some(1));
    }

    fn estimate(rows: u64, bytes: Option<u64>) -> Estimate {
        Estimate {
            rows,
            bytes,
            alias: "t".into(),
            columns: vec![],
            column_ndv: HashMap::new(),
            join_ndv_used: false,
        }
    }

    #[test]
    fn exact_source_broadcast_bounds_ignore_stale_and_incomplete_documents() {
        let mut source = SourceStatistics {
            identity_sha256: "current".into(),
            row_count: 10,
            file_count: 1,
            row_groups: None,
            bytes: Some(BROADCAST_BUILD_MAX_BYTES + 1),
            columns: vec!["id".into()],
            schema: Arc::new(Schema::new(vec![arrow::datatypes::Field::new(
                "id",
                DataType::Int64,
                false,
            )])),
            delta_version: None,
            parquet_listing: None,
        };
        let mut stored = table_statistics(1);
        stored.bytes = 1;
        let scan = sql_to_logical_plan("SELECT * FROM small WHERE id = 5000").unwrap();
        let stale = RelationStatistics::from_source(&source, Some(Arc::new(stored.clone())));
        assert!(stale.table.is_none());
        let bound = relation(&scan, &mut |_| Some(stale.clone())).unwrap();
        assert_eq!(bound.rows, 10);
        assert_eq!(bound.bytes, source.bytes);
        assert!(
            bound.column_ndv.is_empty(),
            "stale source statistics must not influence join ordering"
        );
        assert_eq!(
            join_distribution(JoinType::Left, Some(&estimate(10_000, None)), Some(&bound)),
            JoinDistribution::Partitioned,
        );

        stored.source_version.identity_sha256 = source.identity_sha256.clone();
        source.bytes = None;
        let missing = RelationStatistics::from_source(&source, Some(Arc::new(stored.clone())));
        assert!(missing.table.is_some());
        assert_eq!(
            missing.bytes(),
            None,
            "an incomplete document cannot supply zero bytes"
        );
        assert_eq!(
            join_distribution(
                JoinType::Left,
                Some(&estimate(10_000, None)),
                Some(&estimate(missing.rows, missing.bytes())),
            ),
            JoinDistribution::Partitioned,
        );

        source.bytes = Some(1_000);
        stored.bytes = BROADCAST_BUILD_MAX_BYTES + 1;
        let fresh = RelationStatistics::from_source(&source, Some(Arc::new(stored)));
        assert_eq!(fresh.bytes(), Some(1_000));
        assert_eq!(
            join_distribution(
                JoinType::Left,
                Some(&estimate(10_000, None)),
                Some(&estimate(fresh.rows, fresh.bytes())),
            ),
            JoinDistribution::BroadcastRight,
        );
    }

    #[test]
    fn filtered_estimates_never_round_a_nonempty_relation_to_zero() {
        assert_eq!(scaled_upper_bound(1, 0.001), 1);
        assert_eq!(scaled_upper_bound(10, 0.101), 2);
        assert_eq!(scaled_upper_bound(10, 0.0), 0);
        assert_eq!(scaled_upper_bound(0, 1.0), 0);
    }

    #[test]
    fn broadcasts_only_a_proven_small_materially_smaller_inner_build() {
        assert_eq!(
            join_distribution(
                JoinType::Inner,
                Some(&estimate(4_000_000, None)),
                Some(&estimate(1_000_000, Some(BROADCAST_BUILD_MAX_BYTES)))
            ),
            JoinDistribution::BroadcastRight
        );
        for (join_type, probe, build) in [
            (JoinType::Inner, 4_000_000, Some(1_000_000)),
            (JoinType::Inner, 3_999_999, Some(1_000_000)),
            (JoinType::Inner, 8_000_000, Some(1_000_001)),
            (JoinType::Inner, 10, None),
        ] {
            assert_eq!(
                join_distribution(
                    join_type,
                    Some(&estimate(probe, None)),
                    build.map(|rows| estimate(rows, None)).as_ref()
                ),
                JoinDistribution::Partitioned
            );
        }
        // Statistics add a byte bound the row count alone cannot see.
        assert_eq!(
            join_distribution(
                JoinType::Inner,
                Some(&estimate(4_000_000, None)),
                Some(&estimate(1_000, Some(BROADCAST_BUILD_MAX_BYTES + 1)))
            ),
            JoinDistribution::Partitioned
        );
    }

    #[test]
    fn broadcasts_a_proven_small_right_side_of_a_left_join() {
        assert_eq!(
            join_distribution(
                JoinType::Left,
                Some(&estimate(4_000_000, Some(128 * 1024 * 1024))),
                Some(&estimate(1_000, Some(8 * 1024 * 1024))),
            ),
            JoinDistribution::BroadcastRight
        );
        assert_eq!(
            join_distribution(
                JoinType::Left,
                Some(&estimate(4_000_000, None)),
                Some(&estimate(1_000, Some(BROADCAST_BUILD_MAX_BYTES + 1))),
            ),
            JoinDistribution::Partitioned
        );
    }

    #[test]
    fn exact_source_byte_hints_reject_an_oversized_broadcast_build() {
        let plan = sql_to_logical_plan("SELECT * FROM big b JOIN small s ON b.id=s.id").unwrap();
        let optimized = optimize_with_statistics(plan, &mut |table| {
            Some(RelationStatistics::exact_with_bytes(
                if table == "small" { 10 } else { 10_000 },
                vec!["id".into()],
                if table == "small" {
                    BROADCAST_BUILD_MAX_BYTES + 1
                } else {
                    1_000
                },
            ))
        });
        let LogicalPlan::Project { input, .. } = optimized else {
            panic!("reordered join projection missing")
        };
        let LogicalPlan::Join { distribution, .. } = *input else {
            panic!("join missing")
        };
        assert_eq!(distribution, JoinDistribution::Partitioned);
    }

    #[test]
    fn leaves_outer_unknown_and_unqualified_joins_unchanged() {
        for sql in [
            "SELECT * FROM small s LEFT JOIN big b ON s.id=b.id",
            "SELECT * FROM small s FULL JOIN big b ON s.id=b.id",
            "SELECT * FROM small s JOIN big b ON id=id",
        ] {
            let plan = sql_to_logical_plan(sql).unwrap();
            let before = format!("{plan:?}");
            assert_eq!(
                format!("{:?}", optimize_with_statistics(plan, &mut stats)),
                before
            );
        }
        let plan = sql_to_logical_plan("SELECT * FROM small s JOIN big b ON s.id=b.id").unwrap();
        let before = format!("{plan:?}");
        assert_eq!(
            format!("{:?}", optimize_with_statistics(plan, &mut |_| None)),
            before
        );
    }

    fn table_statistics(rows: u64) -> TableStatistics {
        let mut distinct = HllSketch::default_precision();
        for value in 0..1000u64 {
            distinct.insert_text(&value.to_string());
        }
        let mut quantiles = KllSketch::default_k();
        for value in 0..rows {
            quantiles.update((value % 1000) as f64);
        }
        let histogram = NumericHistogram::from_quantiles(Some(&quantiles));
        TableStatistics {
            version: kaveon_core::statistics::TABLE_STATISTICS_VERSION,
            table_id: TableId::new("table:events").unwrap(),
            source_version: SourceVersion {
                identity_sha256: "abc".into(),
                kind: SourceVersionKind::File,
            },
            computed_at_ms: 0,
            depth: StatisticsDepth::Full,
            format: kaveon_core::DataFormat::Parquet,
            location: "/lake/t".into(),
            rows,
            bytes: rows * 100,
            files: 1,
            row_groups: None,
            uncompressed_bytes: None,
            last_modified_ms: None,
            partition_columns: Vec::new(),
            columns: vec![
                ColumnStatistics {
                    name: "id".into(),
                    data_type: DataType::Int64,
                    null_count: Some(0),
                    min: Some(StatValue::Int(0)),
                    max: Some(StatValue::Int(999)),
                    bounds_exact: true,
                    distinct: Some(distinct),
                    distinct_exact: None,
                    quantiles: Some(quantiles),
                    histogram,
                    bytes: None,
                },
                ColumnStatistics {
                    name: "region".into(),
                    data_type: DataType::Utf8,
                    null_count: Some(rows / 10),
                    min: Some(StatValue::Text("east".into())),
                    max: Some(StatValue::Text("west".into())),
                    bounds_exact: true,
                    distinct: None,
                    distinct_exact: Some(4),
                    quantiles: None,
                    histogram: None,
                    bytes: None,
                },
            ],
            per_file: Vec::new(),
            per_file_complete: false,
        }
    }

    /// The predicate of `SELECT * FROM events WHERE <sql_predicate>`.
    fn predicate_of(sql_predicate: &str) -> Expr {
        let plan =
            sql_to_logical_plan(&format!("SELECT * FROM events WHERE {sql_predicate}")).unwrap();
        let filter = match plan {
            LogicalPlan::Project { input, .. } => *input,
            other => other,
        };
        let LogicalPlan::Filter { predicate, .. } = filter else {
            panic!("filter");
        };
        predicate
    }

    fn selectivity(sql_predicate: &str) -> f64 {
        filter_selectivity(&predicate_of(sql_predicate), &table_statistics(1_000_000))
    }

    #[test]
    fn selectivity_follows_distinct_counts_bounds_nulls_and_quantiles() {
        let close = |actual: f64, expected: f64| {
            assert!((actual - expected).abs() < 0.02, "{actual} vs {expected}");
        };
        close(selectivity("id = 5"), 0.001);
        close(selectivity("id <> 5"), 0.999);
        close(selectivity("id = 5000"), 0.0);
        close(selectivity("id < 0"), 0.0);
        close(selectivity("id < 250"), 0.25);
        close(selectivity("id >= 750"), 0.25);
        close(selectivity("id BETWEEN 100 AND 199"), 0.1);
        close(
            selectivity("id >= 100 AND id < 200 AND region = 'east'"),
            0.1 * 0.9 / 4.0,
        );
        close(selectivity("id > 500 AND id < 400"), 0.0);
        close(selectivity("region = 'east'"), 0.9 / 4.0);
        close(selectivity("region IS NULL"), 0.1);
        close(selectivity("region IS NOT NULL"), 0.9);
        close(selectivity("region IN ('east', 'west')"), 0.45);
        close(selectivity("id < 250 OR id >= 750"), 0.5);
        close(selectivity("id < 250 OR id < 750"), 0.75);
        close(selectivity("id < 500 OR id > 500"), 0.999);
        close(selectivity("id <= 500 OR id > 500"), 1.0);
        close(selectivity("NOT (id < 250)"), 0.75);
        close(selectivity("region LIKE 'e%'"), 1.0);
        close(selectivity("region = 'zulu'"), 0.0);
        close(selectivity("other = 1"), 1.0);
        // Without quantiles, a range interpolates between the bounds.
        let mut table = table_statistics(1_000_000);
        table.columns[0].quantiles = None;
        close(
            filter_selectivity(&predicate_of("id < 250"), &table),
            250.0 / 999.0,
        );
        close(
            filter_selectivity(&predicate_of("id BETWEEN 100 AND 199"), &table),
            99.0 / 999.0,
        );
        close(filter_selectivity(&predicate_of("id > 2000"), &table), 0.0);
    }

    #[test]
    fn date_range_selectivity_uses_the_typed_date_sketch() {
        // The 504M-row qualification includes date-window shapes such as
        // Y02/Y03. Keep a small deterministic equivalent here so a DATE
        // literal's day-number representation is proven to reach the same
        // range estimator used for numeric statistics.
        let mut table = table_statistics(366);
        table.columns[0].data_type = DataType::Date32;
        table.columns[0].min = Some(StatValue::Date(0));
        table.columns[0].max = Some(StatValue::Date(365));

        let predicate = predicate_of("id >= DATE '1970-04-01' AND id < DATE '1970-07-01'");
        let estimated = filter_selectivity(&predicate, &table);
        assert!(
            (estimated - 0.25).abs() < 0.04,
            "three-month date window should estimate near one quarter of the year, got {estimated}"
        );
    }

    #[test]
    fn a_filtered_scan_with_statistics_becomes_the_build_side_by_estimated_rows() {
        // Two tables of the same size; the filter on events keeps 0.1 % and
        // the statistics know it, so events broadcasts under other.
        let mut lookup = |table: &str| {
            Some(RelationStatistics {
                rows: 1_000_000,
                columns: vec!["id".into(), "region".into()],
                bytes_hint: Some(100_000_000),
                table: (table == "events").then(|| Arc::new(table_statistics(1_000_000))),
            })
        };
        let plan = sql_to_logical_plan(
            "SELECT * FROM events e JOIN other o ON e.id = o.id WHERE e.id = 5",
        )
        .unwrap();
        let plan = crate::rules::push_filter_down(plan);
        let plan = optimize_with_statistics(plan, &mut lookup);
        fn find_join(plan: &LogicalPlan) -> Option<(&LogicalPlan, &LogicalPlan, JoinDistribution)> {
            match plan {
                LogicalPlan::Join {
                    left,
                    right,
                    distribution,
                    ..
                } => Some((left, right, *distribution)),
                LogicalPlan::Project { input, .. } | LogicalPlan::Filter { input, .. } => {
                    find_join(input)
                }
                _ => None,
            }
        }
        let (left, right, distribution) = find_join(&plan).expect("a join");
        assert_eq!(distribution, JoinDistribution::BroadcastRight);
        assert!(matches!(
            left,
            LogicalPlan::Filter { input, .. }
                if matches!(input.as_ref(), LogicalPlan::Scan { table, .. } if table == "other")
        ));
        assert!(matches!(right, LogicalPlan::Filter { .. }));
        // Without the table's statistics the filtered side is an upper
        // bound of equal size: no swap, no broadcast — the plan of today.
        let plan = sql_to_logical_plan(
            "SELECT * FROM events e JOIN other o ON e.id = o.id WHERE e.id = 5",
        )
        .unwrap();
        let plan = crate::rules::push_filter_down(plan);
        let plan = optimize_with_statistics(plan, &mut |_| {
            Some(RelationStatistics::exact(
                1_000_000,
                vec!["id".into(), "region".into()],
            ))
        });
        let (left, _, distribution) = find_join(&plan).expect("a join");
        assert_eq!(distribution, JoinDistribution::Partitioned);
        assert!(matches!(left, LogicalPlan::Filter { .. }));
    }

    #[test]
    fn a_limited_build_relation_uses_its_cardinality_bound_for_broadcast() {
        let plan = LogicalPlan::Join {
            left: Box::new(LogicalPlan::Scan {
                table: "large".into(),
                alias: Some("l".into()),
                columns: None,
            }),
            right: Box::new(LogicalPlan::Limit {
                input: Box::new(LogicalPlan::Scan {
                    table: "lookup".into(),
                    alias: Some("r".into()),
                    columns: None,
                }),
                count: 100,
            }),
            join_type: JoinType::Inner,
            condition: Some(Expr::BinaryOp {
                left: Box::new(Expr::Column("l.id".into())),
                op: BinaryOp::Eq,
                right: Box::new(Expr::Column("r.id".into())),
            }),
            assert_single_match: false,
            using_columns: None,
            distribution: JoinDistribution::Partitioned,
        };
        let optimized = optimize_with_statistics(plan, &mut |table| {
            Some(RelationStatistics::exact_with_bytes(
                if table == "large" {
                    10_000_000
                } else {
                    1_000_000
                },
                vec!["id".into()],
                1_000_000,
            ))
        });
        let LogicalPlan::Join { distribution, .. } = optimized else {
            panic!("join was unexpectedly rewritten");
        };
        assert_eq!(distribution, JoinDistribution::BroadcastRight);
    }
}
