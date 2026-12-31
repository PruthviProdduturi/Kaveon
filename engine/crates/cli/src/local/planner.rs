use kaveon_core::{
    BatchOperator, BatchSource, CatalogManager, DataFormat, Expr, KaveonError, Result, ScalarValue,
    TableReference,
};
use kaveon_exec::aggregate::{AggExpr, AggFunc, HashAggregate};
use kaveon_exec::distinct::DistinctOperator;
use kaveon_exec::filter::FilterOperator;
use kaveon_exec::join::{HashJoin, JoinType as PhysicalJoinType};
use kaveon_exec::limit::LimitOperator;
use kaveon_exec::offset::OffsetOperator;
use kaveon_exec::project::ProjectOperator;
use kaveon_exec::scan::ScanOperator;
use kaveon_exec::semijoin::SemiJoinOperator;
use kaveon_exec::setop::{SetOpMode, SetOpOperator};
use kaveon_exec::sort::{SortExpr, SortOperator};
use kaveon_exec::topn::TopNOperator;
use kaveon_exec::union::UnionOperator;
use kaveon_exec::unnest::UnnestOperator;
use kaveon_exec::window::WindowOperator;
use kaveon_sql::logical_plan::{AggregateExpr, JoinType, LogicalPlan};
use kaveon_storage::{DeltaTableReader, ObjectDeltaReader, ObjectParquetReader, ParquetReader};

const AGGREGATE_FUNCTIONS: &[&str] = kaveon_core::AGGREGATE_FUNCTION_NAMES;

pub fn plan_to_operator(
    plan: &LogicalPlan,
    catalog: &CatalogManager,
) -> Result<Box<dyn BatchOperator>> {
    plan_with_predicate(plan, catalog, None)
}

fn plan_with_predicate(
    plan: &LogicalPlan,
    catalog: &CatalogManager,
    storage_predicate: Option<&kaveon_core::StoragePredicate>,
) -> Result<Box<dyn BatchOperator>> {
    match plan {
        LogicalPlan::Unnest {
            expressions,
            columns,
            with_ordinality,
            ordinality_column,
            ordinality_start,
        } => Ok(Box::new(UnnestOperator::new(
            expressions,
            columns.clone(),
            *with_ordinality,
            ordinality_column.clone(),
            *ordinality_start,
        )?)),
        LogicalPlan::Scan { table, columns, .. } => {
            let reference = TableReference::parse(table);
            let resolved = catalog.resolve_table(&reference)?;
            let path = resolved.full_path();

            let source: Box<dyn BatchSource> = match resolved.table.format {
                DataFormat::Parquet => {
                    if path.starts_with("s3://") || path.starts_with("abfss://") {
                        let mut reader = ObjectParquetReader::from_uri(&path)?;
                        if let Some(predicate) = storage_predicate {
                            reader = reader.with_predicate(predicate.clone());
                        }
                        if let Some(cols) = columns {
                            reader = reader.with_columns(cols.clone());
                        }
                        return Ok(Box::new(ScanOperator::new(
                            Box::new(reader.read_blocking()?),
                            columns.as_deref(),
                        )?));
                    }
                    let mut reader = ParquetReader::new(&path);
                    if let Some(predicate) = storage_predicate {
                        reader = reader.with_predicate(predicate.clone());
                    }
                    if let Some(cols) = columns {
                        reader = reader.with_columns(cols.clone());
                    }
                    Box::new(reader.read().map_err(|e| {
                        KaveonError::Execution(format!("failed to open '{path}': {e}"))
                    })?)
                }
                DataFormat::Delta => {
                    if path.starts_with("s3://") || path.starts_with("abfss://") {
                        let mut reader = ObjectDeltaReader::from_uri(&path)?;
                        if let Some(predicate) = storage_predicate {
                            reader = reader.with_predicate(predicate.clone());
                        }
                        if let Some(cols) = columns {
                            reader = reader.with_columns(cols.clone());
                        }
                        return Ok(Box::new(ScanOperator::new(
                            Box::new(reader.read_blocking()?),
                            columns.as_deref(),
                        )?));
                    }
                    let mut reader = DeltaTableReader::new(&path);
                    if let Some(predicate) = storage_predicate {
                        reader = reader.with_predicate(predicate.clone());
                    }
                    if let Some(cols) = columns {
                        reader = reader.with_columns(cols.clone());
                    }
                    Box::new(reader.read().map_err(|e| {
                        KaveonError::Execution(format!("failed to open '{path}': {e}"))
                    })?)
                }
                DataFormat::Iceberg => {
                    let mut reader = kaveon_storage::IcebergReader::new(&path);
                    if let Some(columns) = columns {
                        reader = reader.with_columns(columns.clone());
                    }
                    Box::new(reader.read_blocking()?)
                }
            };
            let scan = ScanOperator::new(source, columns.as_deref())?;
            Ok(Box::new(scan))
        }

        LogicalPlan::Join {
            left,
            right,
            join_type,
            condition,
            assert_single_match,
            ..
        } => {
            let left_qualifier = relation_qualifier(left);
            let right_qualifier = relation_qualifier(right);
            let left = plan_to_operator(left, catalog)?;
            let right = plan_to_operator(right, catalog)?;
            let (keys, residual) = join_keys_and_residual(condition.as_ref())?;
            Ok(Box::new(
                HashJoin::try_new_qualified_with_residual(
                    left,
                    right,
                    physical_join_type(*join_type),
                    keys,
                    left_qualifier.as_deref(),
                    right_qualifier.as_deref(),
                    residual,
                )?
                .with_single_match_assertion(*assert_single_match),
            ))
        }

        LogicalPlan::Filter { input, predicate } => {
            let pushed = kaveon_optim::rules::to_storage_predicate(predicate);
            let source = plan_with_predicate(input, catalog, pushed.as_ref())?;
            Ok(Box::new(FilterOperator::new(source, predicate.clone())))
        }

        LogicalPlan::Project { input, columns } => {
            let source = plan_to_operator(input, catalog)?;

            let has_star = columns.iter().any(|e| matches!(e, Expr::Star));
            if has_star && columns.len() == 1 {
                return Ok(source);
            }

            if has_star {
                return Ok(source);
            }

            let exprs: Vec<Expr> = columns.iter().map(rewrite_agg_refs).collect();

            Ok(Box::new(ProjectOperator::new(source, exprs)?))
        }

        LogicalPlan::Aggregate {
            input,
            group_by,
            aggregates,
        } => {
            if group_by.is_empty()
                && !aggregates.is_empty()
                && storage_predicate.is_none()
                && aggregates.iter().all(|aggregate| {
                    matches!(
                        aggregate,
                        AggregateExpr::Count {
                            expr: Expr::Star,
                            distinct: false
                        }
                    )
                })
                && let LogicalPlan::Scan { table, columns, .. } = input.as_ref()
                && let Some(operator) = kaveon_exec::metadata_count::MetadataCount::try_new(
                    catalog,
                    table,
                    columns.as_deref(),
                    aggregates.len(),
                    None,
                )?
            {
                return Ok(Box::new(operator));
            }
            let source = plan_to_operator(input, catalog)?;

            let group_cols: Vec<String> = group_by
                .iter()
                .map(|e| match e {
                    Expr::Column(name) => resolve_column_name(source.schema(), name),
                    _ => Err(KaveonError::Execution(
                        "only column references supported in GROUP BY".into(),
                    )),
                })
                .collect::<Result<_>>()?;

            let agg_exprs: Vec<AggExpr> = aggregates
                .iter()
                .map(|aggregate| logical_agg_to_exec(aggregate, source.schema()))
                .collect::<Result<_>>()?;

            Ok(Box::new(HashAggregate::new(source, group_cols, agg_exprs)?))
        }

        LogicalPlan::Sort { input, order_by } => {
            let source = plan_to_operator(input, catalog)?;
            let ordering = order_by
                .iter()
                .map(|(expr, ascending, nulls_first)| {
                    SortExpr::new(expr.clone(), *ascending).with_nulls_first(*nulls_first)
                })
                .collect();
            Ok(Box::new(SortOperator::new(source, ordering)?))
        }

        LogicalPlan::Limit { input, count } => {
            if let Some(top_n) = plan.top_n() {
                let source = plan_to_operator(top_n.input, catalog)?;
                let ordering = top_n
                    .order_by
                    .iter()
                    .map(|(expr, ascending, nulls_first)| {
                        SortExpr::new(expr.clone(), *ascending).with_nulls_first(*nulls_first)
                    })
                    .collect();
                let retained = TopNOperator::new(source, ordering, top_n.retained())?;
                return Ok(if top_n.skip > 0 {
                    Box::new(OffsetOperator::new(Box::new(retained), top_n.skip))
                } else {
                    Box::new(retained)
                });
            }
            let source = plan_to_operator(input, catalog)?;
            Ok(Box::new(LimitOperator::new(source, *count)))
        }

        LogicalPlan::Offset { input, count } => {
            let source = plan_to_operator(input, catalog)?;
            Ok(Box::new(OffsetOperator::new(source, *count)))
        }

        LogicalPlan::Distinct { input } => {
            let source = plan_to_operator(input, catalog)?;
            Ok(Box::new(DistinctOperator::new(source)))
        }

        LogicalPlan::Union { inputs, .. } => {
            let operators: Vec<Box<dyn BatchOperator>> = inputs
                .iter()
                .map(|p| plan_to_operator(p, catalog))
                .collect::<Result<_>>()?;
            Ok(Box::new(UnionOperator::new(operators)))
        }

        LogicalPlan::Window {
            input,
            window_exprs,
        } => {
            let source = plan_to_operator(input, catalog)?;
            Ok(Box::new(WindowOperator::new(source, window_exprs.clone())?))
        }

        LogicalPlan::Intersect { left, right, all } => {
            let left = plan_to_operator(left, catalog)?;
            let right = plan_to_operator(right, catalog)?;
            Ok(Box::new(SetOpOperator::new(
                left,
                right,
                if *all {
                    SetOpMode::IntersectAll
                } else {
                    SetOpMode::Intersect
                },
            )))
        }

        LogicalPlan::Except { left, right, all } => {
            let left = plan_to_operator(left, catalog)?;
            let right = plan_to_operator(right, catalog)?;
            Ok(Box::new(SetOpOperator::new(
                left,
                right,
                if *all {
                    SetOpMode::ExceptAll
                } else {
                    SetOpMode::Except
                },
            )))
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
            let operator = SemiJoinOperator::new(
                plan_to_operator(left, catalog)?,
                plan_to_operator(right, catalog)?,
                left_key.clone(),
                right_key.clone(),
                matches!(plan, LogicalPlan::AntiJoin { .. }),
            )?;
            Ok(Box::new(match residual {
                Some(residual) => operator.with_residual(residual.clone())?,
                None => operator,
            }))
        }
    }
}

fn rewrite_agg_refs(expr: &Expr) -> Expr {
    match expr {
        Expr::Function { name, args } => {
            if AGGREGATE_FUNCTIONS.contains(&name.as_str()) {
                let col = agg_output_name(name, args);
                Expr::Column(col)
            } else {
                expr.clone()
            }
        }
        Expr::Alias { expr: inner, name } => match inner.as_ref() {
            Expr::Function { name: fname, args }
                if AGGREGATE_FUNCTIONS.contains(&fname.as_str()) =>
            {
                let col = agg_output_name(fname, args);
                Expr::Alias {
                    expr: Box::new(Expr::Column(col)),
                    name: name.clone(),
                }
            }
            _ => Expr::Alias {
                expr: Box::new(rewrite_agg_refs(inner)),
                name: name.clone(),
            },
        },
        Expr::BinaryOp { left, op, right } => Expr::BinaryOp {
            left: Box::new(rewrite_agg_refs(left)),
            op: *op,
            right: Box::new(rewrite_agg_refs(right)),
        },
        Expr::Case {
            operand,
            when_then,
            else_expr,
        } => Expr::Case {
            operand: operand.as_ref().map(|e| Box::new(rewrite_agg_refs(e))),
            when_then: when_then
                .iter()
                .map(|(w, t)| (rewrite_agg_refs(w), rewrite_agg_refs(t)))
                .collect(),
            else_expr: else_expr.as_ref().map(|e| Box::new(rewrite_agg_refs(e))),
        },
        Expr::Cast {
            expr: inner,
            data_type,
        } => Expr::Cast {
            expr: Box::new(rewrite_agg_refs(inner)),
            data_type: data_type.clone(),
        },
        _ => expr.clone(),
    }
}

fn logical_agg_to_exec(
    agg: &AggregateExpr,
    input_schema: &arrow::datatypes::SchemaRef,
) -> Result<AggExpr> {
    let (func, expr, distinct) = match agg {
        AggregateExpr::Count { expr, distinct } => (AggFunc::Count, expr, *distinct),
        AggregateExpr::Sum { expr, distinct } => (AggFunc::Sum, expr, *distinct),
        AggregateExpr::Avg { expr, distinct } => (AggFunc::Avg, expr, *distinct),
        AggregateExpr::StringAgg { expr, distinct, .. } => (AggFunc::StringAgg, expr, *distinct),
        AggregateExpr::ArrayAgg { expr, distinct, .. } => (AggFunc::ArrayAgg, expr, *distinct),
        AggregateExpr::Min(e) => (AggFunc::Min, e, false),
        AggregateExpr::Max(e) => (AggFunc::Max, e, false),
        AggregateExpr::BitwiseAnd(e) => (AggFunc::BitwiseAnd, e, false),
        AggregateExpr::BitwiseOr(e) => (AggFunc::BitwiseOr, e, false),
        AggregateExpr::BitwiseXor(e) => (AggFunc::BitwiseXor, e, false),
        AggregateExpr::Histogram(e) => (AggFunc::Histogram, e, false),
        AggregateExpr::MapAgg(e) => (AggFunc::MapAgg, e, false),
        AggregateExpr::MapUnion(e) => (AggFunc::MapUnion, e, false),
        AggregateExpr::MultimapAgg(e) => (AggFunc::MultimapAgg, e, false),
        AggregateExpr::MinBy(e) => (AggFunc::MinBy, e, false),
        AggregateExpr::MaxBy(e) => (AggFunc::MaxBy, e, false),
        AggregateExpr::Corr(e) => (AggFunc::Corr, e, false),
        AggregateExpr::CovarPop(e) => (AggFunc::CovarPop, e, false),
        AggregateExpr::CovarSamp(e) => (AggFunc::CovarSamp, e, false),
        AggregateExpr::GeometricMean(e) => (AggFunc::GeometricMean, e, false),
        AggregateExpr::Skewness(e) => (AggFunc::Skewness, e, false),
        AggregateExpr::Kurtosis(e) => (AggFunc::Kurtosis, e, false),
        AggregateExpr::RegrSlope(e) => (AggFunc::RegrSlope, e, false),
        AggregateExpr::RegrIntercept(e) => (AggFunc::RegrIntercept, e, false),
        AggregateExpr::BoolAnd(e) | AggregateExpr::Every(e) => (AggFunc::BoolAnd, e, false),
        AggregateExpr::BoolOr(e) => (AggFunc::BoolOr, e, false),
        AggregateExpr::StddevPop { expr, distinct } => (AggFunc::StddevPop, expr, *distinct),
        AggregateExpr::StddevSamp { expr, distinct } => (AggFunc::StddevSamp, expr, *distinct),
        AggregateExpr::VariancePop { expr, distinct } => (AggFunc::VariancePop, expr, *distinct),
        AggregateExpr::VarianceSamp { expr, distinct } => (AggFunc::VarianceSamp, expr, *distinct),
        AggregateExpr::ApproxDistinct { expr, .. } => (AggFunc::ApproxDistinct, expr, false),
        AggregateExpr::ApproxPercentile { expr, .. } => (AggFunc::ApproxPercentile, expr, false),
        AggregateExpr::ApproxDistinctState(e) => (AggFunc::ApproxDistinctState, e, false),
        AggregateExpr::ApproxSet(e) => (AggFunc::ApproxSet, e, false),
        AggregateExpr::MergeHll(e) => (AggFunc::MergeHll, e, false),
        AggregateExpr::ColumnStatistics(e) => (AggFunc::ColumnStatistics, e, false),
    };

    let column = match expr {
        Expr::Column(name) => resolve_column_name(input_schema, name)?,
        Expr::Star => "*".to_owned(),
        _ => {
            return Err(KaveonError::Execution(
                "only column references supported in aggregate functions".into(),
            ));
        }
    };

    let mut expression = AggExpr::new(func, column);
    if let AggregateExpr::StringAgg {
        delimiter,
        order_desc,
        ..
    } = agg
    {
        let Expr::Literal(ScalarValue::Utf8(value)) = delimiter else {
            return Err(KaveonError::Execution(
                "STRING_AGG separator must be a text literal".into(),
            ));
        };
        if value.len() > 64 * 1024 {
            return Err(KaveonError::Execution(
                "STRING_AGG separator exceeds the 64 KiB limit".into(),
            ));
        }
        expression.delimiter = Some(value.clone());
        expression.string_agg_order_desc = *order_desc;
    }
    if let AggregateExpr::ArrayAgg { order_by, .. } = agg {
        let mut resolved = Vec::with_capacity(order_by.len());
        for (order_expression, ascending, nulls_first) in order_by {
            let Expr::Column(name) = order_expression else {
                return Err(KaveonError::Execution(
                    "ARRAY_AGG ORDER BY currently requires column references".into(),
                ));
            };
            let column = resolve_column_name(input_schema, name)?;
            resolved.push((column, *ascending, *nulls_first));
        }
        if !resolved.is_empty() {
            expression.array_agg_order_by = Some(resolved);
        }
    }
    if let AggregateExpr::ArrayAgg {
        filter: Some(filter),
        ..
    } = agg
    {
        let Expr::Column(name) = filter else {
            return Err(KaveonError::Execution(
                "ARRAY_AGG FILTER requires a materialized BOOLEAN input column".into(),
            ));
        };
        expression.array_agg_filter = Some(resolve_column_name(input_schema, name)?);
    }
    if let AggregateExpr::ApproxPercentile { percentiles, .. } = agg {
        expression.percentiles = Some(percentiles.clone());
    } else if let AggregateExpr::ApproxDistinct {
        max_error: Some(error),
        ..
    } = agg
    {
        expression.sql_hll = true;
        expression.hll_precision = kaveon_core::HllSketch::precision_for_error(*error);
    }
    // Every planner names the output by the same rule the projection binds
    // by: the function and its arguments as written.
    if expression.output_name() != agg.output_name() {
        expression = expression.with_alias(agg.output_name());
    }
    Ok(if distinct {
        expression.distinct()
    } else {
        expression
    })
}

fn resolve_column_name(schema: &arrow::datatypes::SchemaRef, name: &str) -> Result<String> {
    if schema.index_of(name).is_ok() {
        return Ok(name.to_owned());
    }
    let unqualified = name.rsplit('.').next().unwrap_or(name);
    let count = schema
        .fields()
        .iter()
        .filter(|field| {
            field.name() == unqualified
                || field
                    .name()
                    .strip_suffix(unqualified)
                    .is_some_and(|prefix| prefix.ends_with('.'))
        })
        .count();
    match count {
        1 => Ok(unqualified.to_owned()),
        0 => Err(KaveonError::Execution(format!(
            "column '{name}' not found in input"
        ))),
        _ => Err(KaveonError::Execution(format!(
            "column '{name}' is ambiguous in input"
        ))),
    }
}

fn physical_join_type(join_type: JoinType) -> PhysicalJoinType {
    match join_type {
        JoinType::Inner => PhysicalJoinType::Inner,
        JoinType::Left => PhysicalJoinType::Left,
        JoinType::Right => PhysicalJoinType::Right,
        JoinType::Full => PhysicalJoinType::Full,
        JoinType::Cross => PhysicalJoinType::Cross,
    }
}

type JoinKeysAndResidual = (Vec<(String, String)>, Option<Expr>);

fn join_keys_and_residual(condition: Option<&Expr>) -> Result<JoinKeysAndResidual> {
    fn flatten(expr: &Expr, terms: &mut Vec<Expr>) {
        if let Expr::And(left, right) = expr {
            flatten(left, terms);
            flatten(right, terms);
        } else {
            terms.push(expr.clone());
        }
    }
    let mut terms = Vec::new();
    if let Some(condition) = condition {
        flatten(condition, &mut terms);
    }
    let mut keys = Vec::new();
    let mut residuals = Vec::new();
    for term in terms {
        match term {
            Expr::BinaryOp {
                left,
                op: kaveon_core::BinaryOp::Eq,
                right,
            } => match (left.as_ref(), right.as_ref()) {
                (Expr::Column(left), Expr::Column(right)) => {
                    keys.push((unqualify(left), unqualify(right)));
                }
                _ => residuals.push(Expr::BinaryOp {
                    left,
                    op: kaveon_core::BinaryOp::Eq,
                    right,
                }),
            },
            other => residuals.push(other),
        }
    }
    let residual = residuals
        .into_iter()
        .reduce(|left, right| Expr::And(Box::new(left), Box::new(right)));
    Ok((keys, residual))
}

fn unqualify(column: &str) -> String {
    column.rsplit('.').next().unwrap_or(column).to_owned()
}

fn relation_qualifier(plan: &LogicalPlan) -> Option<String> {
    match plan {
        LogicalPlan::Scan { table, alias, .. } => Some(
            alias
                .clone()
                .unwrap_or_else(|| table.rsplit('.').next().unwrap_or(table).to_owned()),
        ),
        // A pushed-down filter keeps its input relation.
        LogicalPlan::Filter { input, .. } => relation_qualifier(input),
        _ => None,
    }
}

fn agg_output_name(func_name: &str, args: &[Expr]) -> String {
    kaveon_core::aggregate_output_name(func_name, args)
}
