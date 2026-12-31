use std::collections::{HashMap, HashSet};

use kaveon_core::{BinaryOp, CompareOp, Expr, ScalarValue, StoragePredicate};
use kaveon_sql::logical_plan::{JoinType, LogicalPlan};

pub fn push_filter_down(plan: LogicalPlan) -> LogicalPlan {
    match plan {
        LogicalPlan::Filter { input, predicate } => {
            let input = push_filter_down(*input);
            push_filter_into(predicate, input)
        }
        LogicalPlan::Project { input, columns } => LogicalPlan::Project {
            input: Box::new(push_filter_down(*input)),
            columns,
        },
        LogicalPlan::Aggregate {
            input,
            group_by,
            aggregates,
        } => LogicalPlan::Aggregate {
            input: Box::new(push_filter_down(*input)),
            group_by,
            aggregates,
        },
        LogicalPlan::Sort { input, order_by } => LogicalPlan::Sort {
            input: Box::new(push_filter_down(*input)),
            order_by,
        },
        LogicalPlan::Limit { input, count } => LogicalPlan::Limit {
            input: Box::new(push_filter_down(*input)),
            count,
        },
        LogicalPlan::Offset { input, count } => LogicalPlan::Offset {
            input: Box::new(push_filter_down(*input)),
            count,
        },
        LogicalPlan::Distinct { input } => LogicalPlan::Distinct {
            input: Box::new(push_filter_down(*input)),
        },
        LogicalPlan::Window {
            input,
            window_exprs,
        } => LogicalPlan::Window {
            input: Box::new(push_filter_down(*input)),
            window_exprs,
        },
        LogicalPlan::Union { inputs, all } => LogicalPlan::Union {
            inputs: inputs.into_iter().map(push_filter_down).collect(),
            all,
        },
        LogicalPlan::Intersect { left, right, all } => LogicalPlan::Intersect {
            left: Box::new(push_filter_down(*left)),
            right: Box::new(push_filter_down(*right)),
            all,
        },
        LogicalPlan::Except { left, right, all } => LogicalPlan::Except {
            left: Box::new(push_filter_down(*left)),
            right: Box::new(push_filter_down(*right)),
            all,
        },
        LogicalPlan::Join {
            left,
            right,
            join_type,
            condition,
            distribution,
            using_columns,
            assert_single_match,
        } => LogicalPlan::Join {
            left: Box::new(push_filter_down(*left)),
            right: Box::new(push_filter_down(*right)),
            join_type,
            condition,
            using_columns,
            distribution,
            assert_single_match,
        },
        LogicalPlan::SemiJoin {
            left,
            right,
            left_key,
            right_key,
            residual,
        } => LogicalPlan::SemiJoin {
            left: Box::new(push_filter_down(*left)),
            right: Box::new(push_filter_down(*right)),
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
            left: Box::new(push_filter_down(*left)),
            right: Box::new(push_filter_down(*right)),
            left_key,
            right_key,
            residual,
            null_aware,
        },
        scan @ LogicalPlan::Scan { .. } => scan,
        unnest @ LogicalPlan::Unnest { .. } => unnest,
    }
}

pub fn push_projection_down(plan: LogicalPlan) -> LogicalPlan {
    prune_columns(plan, None)
}

fn prune_columns(plan: LogicalPlan, required: Option<HashSet<String>>) -> LogicalPlan {
    match plan {
        LogicalPlan::Scan {
            table,
            alias,
            columns,
        } => {
            let projected = required
                .filter(|columns| !columns.is_empty())
                .map(|columns| {
                    let mut columns = columns
                        .into_iter()
                        .map(|column| column.rsplit('.').next().unwrap_or(&column).to_owned())
                        .collect::<Vec<_>>();
                    columns.sort();
                    columns.dedup();
                    columns
                })
                .or(columns);
            LogicalPlan::Scan {
                table,
                alias,
                columns: projected,
            }
        }
        // A node asked for everything (`required` None) asks its input
        // for everything; only a named set of columns grows by what the
        // node itself reads.
        LogicalPlan::Filter { input, predicate } => {
            let required = required.map(|mut columns| {
                collect_columns(&predicate, &mut columns);
                columns
            });
            LogicalPlan::Filter {
                input: Box::new(prune_columns(*input, required)),
                predicate,
            }
        }
        LogicalPlan::Project { input, columns } => {
            let mut input_columns = HashSet::new();
            for expression in &columns {
                collect_columns(expression, &mut input_columns);
            }
            LogicalPlan::Project {
                input: Box::new(prune_columns(*input, Some(input_columns))),
                columns,
            }
        }
        LogicalPlan::Aggregate {
            input,
            group_by,
            aggregates,
        } => {
            let mut input_columns = HashSet::new();
            for expression in &group_by {
                collect_columns(expression, &mut input_columns);
            }
            for aggregate in &aggregates {
                collect_columns(aggregate.argument(), &mut input_columns);
                for expression in aggregate.ordering_expressions() {
                    collect_columns(expression, &mut input_columns);
                }
            }
            LogicalPlan::Aggregate {
                input: Box::new(prune_columns(*input, Some(input_columns))),
                group_by,
                aggregates,
            }
        }
        LogicalPlan::Sort { input, order_by } => {
            let required = required.map(|mut columns| {
                for (expression, _, _) in &order_by {
                    collect_columns(expression, &mut columns);
                }
                columns
            });
            LogicalPlan::Sort {
                input: Box::new(prune_columns(*input, required)),
                order_by,
            }
        }
        LogicalPlan::Limit { input, count } => LogicalPlan::Limit {
            input: Box::new(prune_columns(*input, required)),
            count,
        },
        LogicalPlan::Offset { input, count } => LogicalPlan::Offset {
            input: Box::new(prune_columns(*input, required)),
            count,
        },
        LogicalPlan::Distinct { input } => LogicalPlan::Distinct {
            input: Box::new(prune_columns(*input, required)),
        },
        LogicalPlan::Window {
            input,
            window_exprs,
        } => {
            let required = required.map(|mut columns| {
                for expr in &window_exprs {
                    collect_columns(expr, &mut columns);
                }
                columns
            });
            LogicalPlan::Window {
                input: Box::new(prune_columns(*input, required)),
                window_exprs,
            }
        }
        LogicalPlan::Intersect { left, right, all } => LogicalPlan::Intersect {
            left: Box::new(prune_columns(*left, required.clone())),
            right: Box::new(prune_columns(*right, required)),
            all,
        },
        LogicalPlan::Except { left, right, all } => LogicalPlan::Except {
            left: Box::new(prune_columns(*left, required.clone())),
            right: Box::new(prune_columns(*right, required)),
            all,
        },
        LogicalPlan::Union { inputs, all } => LogicalPlan::Union {
            inputs: inputs
                .into_iter()
                .map(|p| prune_columns(p, required.clone()))
                .collect(),
            all,
        },
        LogicalPlan::Join {
            left,
            right,
            join_type,
            condition,
            distribution,
            using_columns,
            assert_single_match,
        } => {
            // Everything above is needed: every input keeps every column.
            let Some(mut columns) = required else {
                return LogicalPlan::Join {
                    left: Box::new(prune_columns(*left, None)),
                    right: Box::new(prune_columns(*right, None)),
                    join_type,
                    condition,
                    using_columns,
                    distribution,
                    assert_single_match,
                };
            };
            if let Some(condition) = &condition {
                collect_columns(condition, &mut columns);
            }
            // A qualified column goes to the side whose relations carry
            // its qualifier; a join of joins routes through every relation
            // beneath it. A bare column, or a side whose output the
            // relation names do not describe, keeps both sides whole.
            let sides = scan_qualifiers(&left).zip(scan_qualifiers(&right));
            let (left_required, right_required) = match sides {
                Some((left_qualifiers, right_qualifiers))
                    if !columns.is_empty()
                        && columns.iter().all(|column| {
                            column.rsplit_once('.').is_some_and(|(qualifier, _)| {
                                left_qualifiers.contains(qualifier)
                                    != right_qualifiers.contains(qualifier)
                            })
                        }) =>
                {
                    let (left_columns, right_columns): (HashSet<_>, HashSet<_>) =
                        columns.into_iter().partition(|column| {
                            column
                                .rsplit_once('.')
                                .is_some_and(|(qualifier, _)| left_qualifiers.contains(qualifier))
                        });
                    (Some(left_columns), Some(right_columns))
                }
                _ => (None, None),
            };
            LogicalPlan::Join {
                left: Box::new(prune_columns(*left, left_required)),
                right: Box::new(prune_columns(*right, right_required)),
                join_type,
                condition,
                using_columns,
                distribution,
                assert_single_match,
            }
        }
        // A semi or anti join emits its left input's rows, which need what
        // is required above plus the probe key and the left columns the
        // residual reads; the subquery side names its own output (its
        // projection prunes beneath it), and a bare scan there is an
        // existence test that reads what it reads.
        LogicalPlan::SemiJoin {
            left,
            right,
            left_key,
            right_key,
            residual,
        } => {
            let left_required = required.map(|mut columns| {
                collect_columns(&left_key, &mut columns);
                collect_residual_left_columns(residual.as_ref(), &right, &mut columns);
                columns
            });
            LogicalPlan::SemiJoin {
                left: Box::new(prune_columns(*left, left_required)),
                right: Box::new(prune_columns(*right, None)),
                left_key,
                right_key,
                residual,
            }
        }
        LogicalPlan::AntiJoin {
            left,
            right,
            left_key,
            right_key,
            residual,
            null_aware,
        } => {
            let left_required = required.map(|mut columns| {
                collect_columns(&left_key, &mut columns);
                collect_residual_left_columns(residual.as_ref(), &right, &mut columns);
                columns
            });
            LogicalPlan::AntiJoin {
                left: Box::new(prune_columns(*left, left_required)),
                right: Box::new(prune_columns(*right, None)),
                left_key,
                right_key,
                residual,
                null_aware,
            }
        }
        unnest @ LogicalPlan::Unnest { .. } => unnest,
    }
}

/// The columns a semi join's residual reads from its left input: its
/// references less the subquery side's output names. The subquery side
/// is a projection whose output the residual reads by name; a bare name
/// among the left's required set would keep a join beneath whole, so
/// only the left's own references are asked for.
fn collect_residual_left_columns(
    residual: Option<&Expr>,
    subquery: &LogicalPlan,
    columns: &mut HashSet<String>,
) {
    let Some(residual) = residual else {
        return;
    };
    let mut references = HashSet::new();
    collect_columns(residual, &mut references);
    let subquery_outputs = projected_names(subquery);
    columns.extend(
        references
            .into_iter()
            .filter(|reference| !subquery_outputs.contains(reference)),
    );
}

/// The output names of a projection at the root of `plan`; empty for any
/// other root, whose residual references then all count as the left's.
fn projected_names(plan: &LogicalPlan) -> HashSet<String> {
    let LogicalPlan::Project { columns, .. } = plan else {
        return HashSet::new();
    };
    columns
        .iter()
        .filter_map(|column| match column {
            Expr::Alias { name, .. } | Expr::Column(name) => Some(name.clone()),
            _ => None,
        })
        .collect()
}

/// Record relation columns read by an expression, excluding bound lambda parameters.
pub fn collect_columns(expression: &Expr, columns: &mut HashSet<String>) {
    collect_columns_scoped(expression, columns, &[]);
}

fn collect_columns_scoped(expression: &Expr, columns: &mut HashSet<String>, bound: &[String]) {
    match expression {
        Expr::Column(name) => {
            if !bound.iter().any(|bound| bound == name) {
                columns.insert(name.to_owned());
            }
        }
        Expr::BinaryOp { left, right, .. } | Expr::And(left, right) | Expr::Or(left, right) => {
            collect_columns_scoped(left, columns, bound);
            collect_columns_scoped(right, columns, bound);
        }
        Expr::IsNull(expression)
        | Expr::IsNotNull(expression)
        | Expr::Not(expression)
        | Expr::Alias {
            expr: expression, ..
        }
        | Expr::Cast {
            expr: expression, ..
        } => collect_columns_scoped(expression, columns, bound),
        Expr::Function { name, args } if name == "__KAVEON_LAMBDA" => {
            let mut lambda_bound = bound.to_vec();
            for parameter in args.iter().take(2) {
                if let Expr::Literal(ScalarValue::Utf8(name)) = parameter {
                    lambda_bound.push(name.clone());
                }
            }
            if let Some(body) = args.get(2) {
                collect_columns_scoped(body, columns, &lambda_bound);
            }
        }
        // SQL Server/Fabric date functions carry an unquoted datepart token
        // (`DATEADD(dd, ...)`, `DATEDIFF(day, ...)`, `DATEPART(yyyy, ...)`).
        // The parser represents that token as a column-shaped expression so
        // it can be normalized by the SQL planner.  It is a unit literal, not
        // a scan column; do not request it from Parquet during projection
        // pushdown.  The evaluator still receives the token as the first
        // function argument and uses it to select the temporal operation.
        Expr::Function { name, args }
            if matches!(
                name.as_str(),
                "DATE_ADD" | "DATE_DIFF" | "DATE_PART" | "DATE_PART_TSQL"
            ) =>
        {
            for argument in args.iter().skip(1) {
                collect_columns_scoped(argument, columns, bound);
            }
        }
        Expr::Function { args, .. } => {
            for argument in args {
                collect_columns_scoped(argument, columns, bound);
            }
        }
        Expr::Case {
            operand,
            when_then,
            else_expr,
        } => {
            if let Some(op) = operand {
                collect_columns_scoped(op, columns, bound);
            }
            for (when, then) in when_then {
                collect_columns_scoped(when, columns, bound);
                collect_columns_scoped(then, columns, bound);
            }
            if let Some(e) = else_expr {
                collect_columns_scoped(e, columns, bound);
            }
        }
        Expr::Like { expr, pattern, .. } => {
            collect_columns_scoped(expr, columns, bound);
            collect_columns_scoped(pattern, columns, bound);
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            collect_columns_scoped(expr, columns, bound);
            collect_columns_scoped(low, columns, bound);
            collect_columns_scoped(high, columns, bound);
        }
        Expr::InList { expr, list, .. } => {
            collect_columns_scoped(expr, columns, bound);
            for item in list {
                collect_columns_scoped(item, columns, bound);
            }
        }
        Expr::WindowFunction {
            args,
            partition_by,
            order_by,
            ..
        } => {
            for arg in args {
                collect_columns_scoped(arg, columns, bound);
            }
            for expr in partition_by {
                collect_columns_scoped(expr, columns, bound);
            }
            for (expr, _, _) in order_by {
                collect_columns_scoped(expr, columns, bound);
            }
        }
        Expr::Extract { expr, .. } => collect_columns_scoped(expr, columns, bound),
        Expr::Literal(_) | Expr::Star => {}
    }
}

/// The relations a join qualifies the columns of `plan` with: scans (and
/// filtered scans) under their alias or table name, through nested joins.
/// None when an input names its own output (a projection or aggregate),
/// which the relation names do not describe.
fn scan_qualifiers(plan: &LogicalPlan) -> Option<HashSet<String>> {
    match plan {
        LogicalPlan::Scan { .. } | LogicalPlan::Filter { .. } => {
            plan_qualifier(plan).map(|qualifier| HashSet::from([qualifier]))
        }
        LogicalPlan::Join { left, right, .. } => {
            let mut qualifiers = scan_qualifiers(left)?;
            qualifiers.extend(scan_qualifiers(right)?);
            Some(qualifiers)
        }
        _ => None,
    }
}

fn plan_qualifier(plan: &LogicalPlan) -> Option<String> {
    match plan {
        LogicalPlan::Scan { table, alias, .. } => Some(
            alias
                .clone()
                .unwrap_or_else(|| table.rsplit('.').next().unwrap_or(table).to_owned()),
        ),
        // A filter keeps its input's relation.
        LogicalPlan::Filter { input, .. } => plan_qualifier(input),
        _ => None,
    }
}

/// The qualifier every column of `expression` carries, when they all carry
/// the same one; None for unqualified or mixed references.
fn expression_qualifier(expression: &Expr) -> Option<String> {
    let mut columns = HashSet::new();
    collect_columns(expression, &mut columns);
    let mut qualifiers = columns.iter().map(|column| {
        column
            .rsplit_once('.')
            .map(|(qualifier, _)| qualifier.to_owned())
    });
    let first = qualifiers.next()??;
    qualifiers
        .all(|qualifier| qualifier.as_deref() == Some(first.as_str()))
        .then_some(first)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ReferencedJoinSide {
    Left,
    Right,
    Both,
    Unknown,
}

/// Classify a predicate by the qualified scan aliases it references. This
/// deliberately fails closed for unqualified columns and duplicate aliases
/// across the two inputs.
fn referenced_join_side(
    expression: &Expr,
    left: &LogicalPlan,
    right: &LogicalPlan,
) -> ReferencedJoinSide {
    let (Some(left_qualifiers), Some(right_qualifiers)) =
        (scan_qualifiers(left), scan_qualifiers(right))
    else {
        return ReferencedJoinSide::Unknown;
    };
    if !left_qualifiers.is_disjoint(&right_qualifiers) {
        return ReferencedJoinSide::Unknown;
    }

    let mut columns = HashSet::new();
    collect_columns(expression, &mut columns);
    if columns.is_empty() {
        return ReferencedJoinSide::Unknown;
    }
    let mut on_left = false;
    let mut on_right = false;
    for column in columns {
        let Some((qualifier, _)) = column.rsplit_once('.') else {
            return ReferencedJoinSide::Unknown;
        };
        if left_qualifiers.contains(qualifier) {
            on_left = true;
        } else if right_qualifiers.contains(qualifier) {
            on_right = true;
        } else {
            return ReferencedJoinSide::Unknown;
        }
    }
    match (on_left, on_right) {
        (true, false) => ReferencedJoinSide::Left,
        (false, true) => ReferencedJoinSide::Right,
        (true, true) => ReferencedJoinSide::Both,
        (false, false) => ReferencedJoinSide::Unknown,
    }
}

/// A top-level projection gives the exact names visible from a derived input.
/// This is used only to prove that a predicate above a LEFT JOIN belongs to
/// its preserved side; unknown projection expressions disable the rewrite.
fn projected_output_names(plan: &LogicalPlan) -> Option<HashSet<String>> {
    let LogicalPlan::Project { columns, .. } = plan else {
        return None;
    };
    columns
        .iter()
        .map(|expression| match expression {
            Expr::Column(name) => Some(name.clone()),
            Expr::Alias { name, .. } => Some(name.clone()),
            _ => None,
        })
        .collect()
}

fn predicate_is_only_on_preserved_side(
    expression: &Expr,
    left: &LogicalPlan,
    right_output_names: &HashSet<String>,
) -> bool {
    let Some(left_qualifiers) = scan_qualifiers(left) else {
        return false;
    };
    let mut columns = HashSet::new();
    collect_columns(expression, &mut columns);
    !columns.is_empty()
        && columns.iter().all(|column| {
            column
                .rsplit_once('.')
                .is_some_and(|(qualifier, _)| left_qualifiers.contains(qualifier))
                && !right_output_names.contains(column)
        })
}

/// The narrow, semantics-preserving equality form admitted as a join key.
/// Expressions, unqualified names, and self-joins with ambiguous aliases are
/// left as residual predicates.
fn orient_cross_join_equi_predicate(
    expression: &Expr,
    left: &LogicalPlan,
    right: &LogicalPlan,
) -> Option<Expr> {
    let Expr::BinaryOp {
        left: first,
        op: BinaryOp::Eq,
        right: second,
    } = expression
    else {
        return None;
    };
    let (Expr::Column(first), Expr::Column(second)) = (first.as_ref(), second.as_ref()) else {
        return None;
    };
    let (Some((first_qualifier, _)), Some((second_qualifier, _))) =
        (first.rsplit_once('.'), second.rsplit_once('.'))
    else {
        return None;
    };
    let (Some(left_qualifiers), Some(right_qualifiers)) =
        (scan_qualifiers(left), scan_qualifiers(right))
    else {
        return None;
    };
    if !left_qualifiers.is_disjoint(&right_qualifiers) {
        return None;
    }
    if left_qualifiers.contains(first_qualifier) && right_qualifiers.contains(second_qualifier) {
        Some(expression.clone())
    } else if left_qualifiers.contains(second_qualifier)
        && right_qualifiers.contains(first_qualifier)
    {
        // SQL predicate operand order is arbitrary, while the hash-join
        // planner expects its first equality operand from the physical left.
        Some(Expr::BinaryOp {
            left: Box::new(Expr::Column(second.clone())),
            op: BinaryOp::Eq,
            right: Box::new(Expr::Column(first.clone())),
        })
    } else {
        None
    }
}

fn conjuncts(expression: Expr, into: &mut Vec<Expr>) {
    match expression {
        Expr::And(left, right) => {
            conjuncts(*left, into);
            conjuncts(*right, into);
        }
        other => into.push(other),
    }
}

fn disjuncts(expression: Expr, into: &mut Vec<Expr>) {
    match expression {
        Expr::Or(left, right) => {
            disjuncts(*left, into);
            disjuncts(*right, into);
        }
        other => into.push(other),
    }
}

fn disjoin(mut expressions: Vec<Expr>) -> Option<Expr> {
    let mut result = expressions.pop()?;
    while let Some(expression) = expressions.pop() {
        result = Expr::Or(Box::new(expression), Box::new(result));
    }
    Some(result)
}

/// Pull an equality that appears in every disjunct of a CROSS JOIN filter
/// into the join key, leaving the branch-specific predicates as a residual
/// filter. This turns patterns such as `(a.id=b.id AND p1) OR
/// (a.id=b.id AND p2)` into an equijoin plus `(p1 OR p2)` without expanding
/// or otherwise changing the original disjunction.
fn extract_common_disjunctive_join_keys(
    expression: &Expr,
    left: &LogicalPlan,
    right: &LogicalPlan,
) -> Option<(Vec<Expr>, Expr)> {
    let mut branches = Vec::new();
    disjuncts(expression.clone(), &mut branches);
    if branches.len() < 2 {
        return None;
    }

    let mut branch_parts = Vec::with_capacity(branches.len());
    for branch in branches {
        let mut parts = Vec::new();
        conjuncts(branch, &mut parts);
        branch_parts.push(parts);
    }

    let candidates = branch_parts[0]
        .iter()
        .filter_map(|part| orient_cross_join_equi_predicate(part, left, right))
        .collect::<Vec<_>>();
    let common = candidates
        .into_iter()
        .filter(|candidate| {
            branch_parts.iter().skip(1).all(|parts| {
                parts.iter().any(|part| {
                    orient_cross_join_equi_predicate(part, left, right).as_ref() == Some(candidate)
                })
            })
        })
        .fold(Vec::<Expr>::new(), |mut keys, candidate| {
            if !keys.contains(&candidate) {
                keys.push(candidate);
            }
            keys
        });
    if common.is_empty() {
        return None;
    }

    let mut residual_branches = Vec::with_capacity(branch_parts.len());
    for parts in branch_parts {
        let residual = parts
            .into_iter()
            .filter(|part| {
                !orient_cross_join_equi_predicate(part, left, right)
                    .as_ref()
                    .is_some_and(|key| common.contains(key))
            })
            .collect::<Vec<_>>();
        // Avoid manufacturing a boolean literal for an empty branch. The
        // ordinary single-equality rewrite can still handle that case.
        let residual = conjoin(residual)?;
        residual_branches.push(residual);
    }

    Some((common, disjoin(residual_branches)?))
}

fn conjoin(mut expressions: Vec<Expr>) -> Option<Expr> {
    let mut result = expressions.pop()?;
    while let Some(expression) = expressions.pop() {
        result = Expr::And(Box::new(expression), Box::new(result));
    }
    Some(result)
}

/// Columns qualified with the scan's own relation become bare column names,
/// which is what storage predicates and the row filter resolve.
fn strip_qualifier(expression: Expr, qualifier: &str) -> Expr {
    let strip = |expr: Box<Expr>| Box::new(strip_qualifier(*expr, qualifier));
    match expression {
        Expr::Column(name) => Expr::Column(match name.rsplit_once('.') {
            Some((prefix, column)) if prefix == qualifier => column.to_owned(),
            _ => name,
        }),
        Expr::Literal(_) | Expr::Star => expression,
        Expr::BinaryOp { left, op, right } => Expr::BinaryOp {
            left: strip(left),
            op,
            right: strip(right),
        },
        Expr::And(left, right) => Expr::And(strip(left), strip(right)),
        Expr::Or(left, right) => Expr::Or(strip(left), strip(right)),
        Expr::IsNull(expr) => Expr::IsNull(strip(expr)),
        Expr::IsNotNull(expr) => Expr::IsNotNull(strip(expr)),
        Expr::Not(expr) => Expr::Not(strip(expr)),
        Expr::Alias { expr, name } => Expr::Alias {
            expr: strip(expr),
            name,
        },
        Expr::Cast { expr, data_type } => Expr::Cast {
            expr: strip(expr),
            data_type,
        },
        Expr::Extract { field, expr } => Expr::Extract {
            field,
            expr: strip(expr),
        },
        Expr::Function { name, args } => Expr::Function {
            name,
            args: args
                .into_iter()
                .map(|arg| strip_qualifier(arg, qualifier))
                .collect(),
        },
        Expr::Case {
            operand,
            when_then,
            else_expr,
        } => Expr::Case {
            operand: operand.map(strip),
            when_then: when_then
                .into_iter()
                .map(|(when, then)| {
                    (
                        strip_qualifier(when, qualifier),
                        strip_qualifier(then, qualifier),
                    )
                })
                .collect(),
            else_expr: else_expr.map(strip),
        },
        Expr::Like {
            expr,
            pattern,
            negated,
            case_insensitive,
        } => Expr::Like {
            expr: strip(expr),
            pattern: strip(pattern),
            negated,
            case_insensitive,
        },
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => Expr::Between {
            expr: strip(expr),
            low: strip(low),
            high: strip(high),
            negated,
        },
        Expr::InList {
            expr,
            list,
            negated,
        } => Expr::InList {
            expr: strip(expr),
            list: list
                .into_iter()
                .map(|item| strip_qualifier(item, qualifier))
                .collect(),
            negated,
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
                .map(|arg| strip_qualifier(arg, qualifier))
                .collect(),
            partition_by: partition_by
                .into_iter()
                .map(|expr| strip_qualifier(expr, qualifier))
                .collect(),
            order_by: order_by
                .into_iter()
                .map(|(expr, ascending, nulls_first)| {
                    (strip_qualifier(expr, qualifier), ascending, nulls_first)
                })
                .collect(),
            frame,
        },
    }
}

/// The part of a filter the storage layer can reason about: a predicate
/// implied by `expr`, so a reader that keeps only the rows (or row groups)
/// satisfying it never drops a row the filter would keep. A conjunct with no
/// storage form is left out, which only weakens the result; anything under
/// NOT is translated exactly or not at all, since the negation of a weaker
/// predicate is not implied by the filter.
pub fn to_storage_predicate(expr: &Expr) -> Option<StoragePredicate> {
    storage_predicate(expr, false)
}

/// A storage predicate equivalent to the complete expression, or `None` if
/// any part of the expression would need to remain in an executor Filter.
/// Unlike [`to_storage_predicate`], this never drops an unsupported AND
/// conjunct, so callers may use it to replace the Filter only when the
/// storage reader also confirms it can evaluate the predicate exactly.
pub fn to_exact_storage_predicate(expr: &Expr) -> Option<StoragePredicate> {
    storage_predicate(expr, true)
}

fn storage_predicate(expr: &Expr, exact: bool) -> Option<StoragePredicate> {
    match expr {
        Expr::BinaryOp { left, op, right } => comparison(left, *op, right),
        Expr::IsNull(expr) => column_name(expr).map(|column| StoragePredicate::IsNull { column }),
        Expr::IsNotNull(expr) => {
            column_name(expr).map(|column| StoragePredicate::IsNotNull { column })
        }
        Expr::And(left, right) => match (
            storage_predicate(left, exact),
            storage_predicate(right, exact),
        ) {
            (Some(left), Some(right)) => Some(StoragePredicate::And(vec![left, right])),
            (Some(predicate), None) | (None, Some(predicate)) if !exact => Some(predicate),
            _ => None,
        },
        Expr::Or(left, right) => Some(StoragePredicate::Or(vec![
            storage_predicate(left, exact)?,
            storage_predicate(right, exact)?,
        ])),
        Expr::Not(expr) => storage_predicate(expr, true)
            .map(|predicate| StoragePredicate::Not(Box::new(predicate))),
        Expr::Like {
            expr,
            pattern,
            negated,
            case_insensitive,
        } => match (column_name(expr), pattern.as_ref()) {
            (Some(column), Expr::Literal(ScalarValue::Utf8(pattern))) => {
                Some(StoragePredicate::Like {
                    column,
                    pattern: pattern.clone(),
                    negated: *negated,
                    case_insensitive: *case_insensitive,
                })
            }
            _ => None,
        },
        Expr::InList {
            expr,
            list,
            negated,
        } => {
            let column = column_name(expr)?;
            let values: Vec<ScalarValue> = list
                .iter()
                .filter_map(|e| match e {
                    Expr::Literal(v) if !matches!(v, ScalarValue::Null) => Some(v.clone()),
                    _ => None,
                })
                .collect();
            if values.len() != list.len() {
                return None;
            }
            let pred = StoragePredicate::In { column, values };
            if *negated {
                Some(StoragePredicate::Not(Box::new(pred)))
            } else {
                Some(pred)
            }
        }
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => {
            let col = column_name(expr)?;
            let lo_val = match low.as_ref() {
                Expr::Literal(v) if !matches!(v, ScalarValue::Null) => v.clone(),
                _ => return None,
            };
            let hi_val = match high.as_ref() {
                Expr::Literal(v) if !matches!(v, ScalarValue::Null) => v.clone(),
                _ => return None,
            };
            let pred = StoragePredicate::And(vec![
                StoragePredicate::Compare {
                    column: col.clone(),
                    op: CompareOp::Ge,
                    value: lo_val,
                },
                StoragePredicate::Compare {
                    column: col,
                    op: CompareOp::Le,
                    value: hi_val,
                },
            ]);
            if *negated {
                Some(StoragePredicate::Not(Box::new(pred)))
            } else {
                Some(pred)
            }
        }
        Expr::Column(_)
        | Expr::Literal(_)
        | Expr::Function { .. }
        | Expr::Star
        | Expr::Alias { .. }
        | Expr::Case { .. }
        | Expr::Cast { .. }
        | Expr::WindowFunction { .. }
        | Expr::Extract { .. } => None,
    }
}

fn push_filter_into(predicate: Expr, input: LogicalPlan) -> LogicalPlan {
    match input {
        LogicalPlan::Project { input, columns } => {
            if let Some(rewritten) = rewrite_for_projection(&predicate, &columns) {
                LogicalPlan::Project {
                    input: Box::new(push_filter_into(rewritten, *input)),
                    columns,
                }
            } else if let LogicalPlan::Aggregate { group_by, .. } = input.as_ref()
                && let Some((pushed, remaining)) =
                    rewrite_group_key_alias_filter(&predicate, &columns, group_by)
            {
                let project = LogicalPlan::Project {
                    input: Box::new(push_filter_into(pushed, *input)),
                    columns,
                };
                match remaining {
                    Some(predicate) => LogicalPlan::Filter {
                        input: Box::new(project),
                        predicate,
                    },
                    None => project,
                }
            } else {
                LogicalPlan::Filter {
                    input: Box::new(LogicalPlan::Project { input, columns }),
                    predicate,
                }
            }
        }
        LogicalPlan::Sort { input, order_by } => LogicalPlan::Sort {
            input: Box::new(push_filter_into(predicate, *input)),
            order_by,
        },
        LogicalPlan::Aggregate {
            input,
            group_by,
            aggregates,
        } => {
            // A predicate on a plain grouping key has the same truth value
            // for every row in its group, so it can run before aggregation.
            // Keep aggregate-output predicates above the aggregate, and do
            // not cross a global aggregate (which emits a row for empty input).
            let group_columns = group_by
                .iter()
                .filter_map(|expression| match expression {
                    Expr::Column(name) => Some(name.clone()),
                    _ => None,
                })
                .collect::<HashSet<_>>();
            if group_by.is_empty() {
                return LogicalPlan::Filter {
                    input: Box::new(LogicalPlan::Aggregate {
                        input,
                        group_by,
                        aggregates,
                    }),
                    predicate,
                };
            }
            let mut parts = Vec::new();
            conjuncts(predicate, &mut parts);
            let (mut pushed, mut remaining) = (Vec::new(), Vec::new());
            for part in parts {
                if !can_move_across_cardinality_change(&part) {
                    remaining.push(part);
                    continue;
                }
                let mut references = HashSet::new();
                collect_columns(&part, &mut references);
                let direct_group_filter =
                    !references.is_empty() && references.is_subset(&group_columns);
                let expression_group_filter =
                    !direct_group_filter && predicate_uses_only_group_expressions(&part, &group_by);
                if direct_group_filter || expression_group_filter {
                    pushed.push(part);
                } else {
                    remaining.push(part);
                }
            }
            let input = match conjoin(pushed) {
                Some(predicate) => push_group_key_input_filter(predicate, *input, &group_by),
                None => *input,
            };
            let aggregate = LogicalPlan::Aggregate {
                input: Box::new(input),
                group_by,
                aggregates,
            };
            match conjoin(remaining) {
                Some(predicate) => LogicalPlan::Filter {
                    input: Box::new(aggregate),
                    predicate,
                },
                None => aggregate,
            }
        }
        LogicalPlan::Filter {
            input,
            predicate: inner,
        } => push_filter_into(Expr::And(Box::new(inner), Box::new(predicate)), *input),
        LogicalPlan::Join {
            left,
            right,
            join_type,
            condition,
            distribution,
            using_columns,
            assert_single_match,
        } => {
            // A conjunct that references one side only moves below the join.
            // An outer join keeps the preserved side's rows whatever the
            // filter says about the other side's columns, so only the
            // preserved side takes filters.
            let (into_left, into_right) = match join_type {
                JoinType::Inner | JoinType::Cross => (true, true),
                JoinType::Left => (true, false),
                JoinType::Right => (false, true),
                JoinType::Full => (false, false),
            };
            let left_qualifier = plan_qualifier(&left);
            let right_qualifier = plan_qualifier(&right);
            let right_output_names = (join_type == JoinType::Left)
                .then(|| projected_output_names(&right))
                .flatten();
            let mut parts = Vec::new();
            conjuncts(predicate, &mut parts);
            let mut cross_join_keys = Vec::new();
            if join_type == JoinType::Cross
                && condition.is_none()
                && using_columns.is_none()
                && !assert_single_match
            {
                let mut rewritten_parts = Vec::with_capacity(parts.len());
                for part in parts {
                    if matches!(part, Expr::Or(_, _))
                        && can_move_across_cardinality_change(&part)
                        && let Some((keys, residual)) =
                            extract_common_disjunctive_join_keys(&part, &left, &right)
                    {
                        cross_join_keys.extend(keys);
                        rewritten_parts.push(residual);
                    } else {
                        rewritten_parts.push(part);
                    }
                }
                parts = rewritten_parts;
            }
            let (mut left_parts, mut right_parts, mut remaining) = (vec![], vec![], vec![]);
            for part in parts {
                if !can_move_across_cardinality_change(&part) {
                    remaining.push(part);
                    continue;
                }
                let qualifier = expression_qualifier(&part);
                if into_left && qualifier.is_some() && qualifier == left_qualifier {
                    left_parts.push(part);
                } else if into_right && qualifier.is_some() && qualifier == right_qualifier {
                    right_parts.push(part);
                } else if join_type == JoinType::Left
                    && right_output_names.as_ref().is_some_and(|names| {
                        predicate_is_only_on_preserved_side(&part, &left, names)
                    })
                {
                    // A predicate over columns visible only from the
                    // preserved input remains valid when evaluated before a
                    // LEFT JOIN. Exact right-side projection names are
                    // required because scalar subqueries can reuse aliases
                    // from the outer query internally.
                    left_parts.push(part);
                } else if matches!(join_type, JoinType::Inner | JoinType::Cross) {
                    match referenced_join_side(&part, &left, &right) {
                        ReferencedJoinSide::Left => left_parts.push(part),
                        ReferencedJoinSide::Right => right_parts.push(part),
                        ReferencedJoinSide::Both
                            if join_type == JoinType::Cross
                                && condition.is_none()
                                && using_columns.is_none()
                                && !assert_single_match =>
                        {
                            if let Some(key) =
                                orient_cross_join_equi_predicate(&part, &left, &right)
                            {
                                cross_join_keys.push(key);
                            } else {
                                remaining.push(part);
                            }
                        }
                        _ => remaining.push(part),
                    }
                } else {
                    remaining.push(part);
                }
            }
            if join_type == JoinType::Inner {
                let original_left_parts = left_parts.clone();
                let original_right_parts = right_parts.clone();
                for (first_column, second_column) in join_equality_pairs(&condition) {
                    let Some(left_qualifier) = &left_qualifier else {
                        continue;
                    };
                    let Some(right_qualifier) = &right_qualifier else {
                        continue;
                    };
                    let (left_column, right_column) = if first_column
                        .starts_with(&format!("{left_qualifier}."))
                        && second_column.starts_with(&format!("{right_qualifier}."))
                    {
                        (first_column, second_column)
                    } else if first_column.starts_with(&format!("{right_qualifier}."))
                        && second_column.starts_with(&format!("{left_qualifier}."))
                    {
                        (second_column, first_column)
                    } else {
                        continue;
                    };
                    if let Some(predicate) = propagated_column_predicate(
                        &original_left_parts,
                        &left_column,
                        &right_column,
                    ) {
                        right_parts.push(predicate);
                    }
                    if let Some(predicate) = propagated_column_predicate(
                        &original_right_parts,
                        &right_column,
                        &left_column,
                    ) {
                        left_parts.push(predicate);
                    }
                }
            }
            let left = match conjoin(left_parts) {
                Some(predicate) => push_filter_into(predicate, *left),
                None => *left,
            };
            let right = match conjoin(right_parts) {
                Some(predicate) => push_filter_into(predicate, *right),
                None => *right,
            };
            let (join_type, condition) = if cross_join_keys.is_empty() {
                (join_type, condition)
            } else {
                // CROSS JOIN plus WHERE a.key = b.key has the same truth
                // table as an INNER JOIN on that equality, including NULL
                // keys (neither form preserves NULL = NULL).
                (JoinType::Inner, conjoin(cross_join_keys))
            };
            let join = LogicalPlan::Join {
                left: Box::new(left),
                right: Box::new(right),
                join_type,
                condition,
                using_columns,
                distribution,
                assert_single_match,
            };
            match conjoin(remaining) {
                Some(predicate) => LogicalPlan::Filter {
                    input: Box::new(join),
                    predicate,
                },
                None => join,
            }
        }
        // A semi or anti join emits rows of its left input, so a filter on
        // its output is a filter on that input.
        LogicalPlan::SemiJoin {
            left,
            right,
            left_key,
            right_key,
            residual,
        } => LogicalPlan::SemiJoin {
            left: Box::new(push_filter_into(predicate, *left)),
            right,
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
            left: Box::new(push_filter_into(predicate, *left)),
            right,
            left_key,
            right_key,
            residual,
            null_aware,
        },
        LogicalPlan::Scan {
            table,
            alias,
            columns,
        } => {
            let qualifier = alias
                .clone()
                .unwrap_or_else(|| table.rsplit('.').next().unwrap_or(&table).to_owned());
            LogicalPlan::Filter {
                input: Box::new(LogicalPlan::Scan {
                    table,
                    alias,
                    columns,
                }),
                predicate: strip_qualifier(predicate, &qualifier),
            }
        }
        boundary => LogicalPlan::Filter {
            input: Box::new(boundary),
            predicate,
        },
    }
}

fn equality_column_literal(parts: &[Expr], column: &str) -> Option<ScalarValue> {
    parts.iter().find_map(|part| {
        if let Expr::And(left, right) = part {
            return equality_column_literal(
                &[left.as_ref().clone(), right.as_ref().clone()],
                column,
            );
        }
        let Expr::BinaryOp {
            left,
            op: BinaryOp::Eq,
            right,
        } = part
        else {
            return None;
        };
        match (left.as_ref(), right.as_ref()) {
            (Expr::Column(name), Expr::Literal(value)) if name == column => Some(value.clone()),
            (Expr::Literal(value), Expr::Column(name)) if name == column => Some(value.clone()),
            _ => None,
        }
    })
}

fn propagated_column_predicate(parts: &[Expr], source: &str, target: &str) -> Option<Expr> {
    parts.iter().find_map(|part| {
        if let Expr::And(left, right) = part {
            return propagated_column_predicate(
                &[left.as_ref().clone(), right.as_ref().clone()],
                source,
                target,
            );
        }
        if let Some(value) = equality_column_literal(std::slice::from_ref(part), source) {
            return Some(Expr::BinaryOp {
                left: Box::new(Expr::Column(target.to_owned())),
                op: BinaryOp::Eq,
                right: Box::new(Expr::Literal(value)),
            });
        }
        let Expr::InList {
            expr,
            list,
            negated: false,
        } = part
        else {
            return None;
        };
        let Expr::Column(column) = expr.as_ref() else {
            return None;
        };
        if column != source || list.is_empty() || list.len() > 64 {
            return None;
        }
        if !list.iter().all(|value| matches!(value, Expr::Literal(_))) {
            return None;
        }
        Some(Expr::InList {
            expr: Box::new(Expr::Column(target.to_owned())),
            list: list.clone(),
            negated: false,
        })
    })
}

fn join_equality_pairs(condition: &Option<Expr>) -> Vec<(String, String)> {
    let Some(condition) = condition else {
        return Vec::new();
    };
    let mut parts = Vec::new();
    conjuncts(condition.clone(), &mut parts);
    parts
        .into_iter()
        .filter_map(|part| {
            let Expr::BinaryOp {
                left,
                op: BinaryOp::Eq,
                right,
            } = part
            else {
                return None;
            };
            let (Expr::Column(left), Expr::Column(right)) = (left.as_ref(), right.as_ref()) else {
                return None;
            };
            Some((left.clone(), right.clone()))
        })
        .collect()
}

fn rewrite_for_projection(predicate: &Expr, columns: &[Expr]) -> Option<Expr> {
    let mut names = HashMap::new();
    for expression in columns {
        match expression {
            Expr::Column(name) => insert_unique(&mut names, name, Expr::Column(name.clone()))?,
            Expr::Alias { expr, name } => {
                let source = column_name(expr)?;
                insert_unique(&mut names, name, Expr::Column(source))?;
            }
            _ => {}
        }
    }
    rewrite_columns(predicate, &names)
}

fn rewrite_group_key_alias_filter(
    predicate: &Expr,
    columns: &[Expr],
    group_by: &[Expr],
) -> Option<(Expr, Option<Expr>)> {
    let mut names = HashMap::new();
    for expression in columns {
        match expression {
            Expr::Column(name) if group_by.iter().any(|key| key == expression) => {
                insert_unique(&mut names, name, Expr::Column(name.clone()))?;
            }
            Expr::Alias { expr, name }
                if group_by.iter().any(|key| key == expr.as_ref())
                    && deterministic_pushdown_expr(expr) =>
            {
                insert_unique(&mut names, name, expr.as_ref().clone())?;
            }
            Expr::Alias { expr, name }
                if group_by
                    .iter()
                    .any(|key| matches!(key, Expr::Column(group_name) if group_name == name))
                    && deterministic_pushdown_expr(expr) =>
            {
                insert_unique(&mut names, name, expr.as_ref().clone())?;
            }
            _ => {}
        }
    }
    if names.is_empty() {
        return None;
    }

    let mut parts = Vec::new();
    conjuncts(predicate.clone(), &mut parts);
    let (mut pushed, mut remaining) = (Vec::new(), Vec::new());
    for part in parts {
        let mut references = HashSet::new();
        collect_columns(&part, &mut references);
        let rewritten = if !references.is_empty()
            && references
                .iter()
                .all(|reference| names.contains_key(reference))
        {
            rewrite_columns(&part, &names)
        } else {
            None
        };
        match rewritten {
            Some(rewritten)
                if predicate_uses_only_group_expressions(
                    &rewritten,
                    &names.values().cloned().collect::<Vec<_>>(),
                ) =>
            {
                pushed.push(rewritten);
            }
            _ => remaining.push(part),
        }
    }
    let pushed = conjoin(pushed)?;
    Some((pushed, conjoin(remaining)))
}

/// When an aggregate groups by a column produced by its input projection,
/// rewrite that projected key only after the aggregate has established that
/// the predicate belongs to a grouping key. This allows deterministic
/// computed keys to filter rows before aggregation without rewriting arbitrary
/// computed projection filters.
fn push_group_key_input_filter(
    predicate: Expr,
    input: LogicalPlan,
    group_by: &[Expr],
) -> LogicalPlan {
    let LogicalPlan::Project { input, columns } = input else {
        return push_filter_into(predicate, input);
    };
    let Some((pushed, remaining)) = rewrite_group_key_alias_filter(&predicate, &columns, group_by)
    else {
        return push_filter_into(predicate, LogicalPlan::Project { input, columns });
    };
    let project = LogicalPlan::Project {
        input: Box::new(push_filter_into(pushed, *input)),
        columns,
    };
    match remaining {
        Some(predicate) => LogicalPlan::Filter {
            input: Box::new(project),
            predicate,
        },
        None => project,
    }
}

/// Computed group keys require a known pure function.
fn deterministic_pushdown_expr(expression: &Expr) -> bool {
    pushdown_functions_allowed(expression, |name| matches!(name, "UPPER" | "LOWER"))
}

/// A join can duplicate rows and an aggregate can combine them. Moving a
/// random draw below either boundary changes which rows share its outcome.
fn can_move_across_cardinality_change(expression: &Expr) -> bool {
    pushdown_functions_allowed(expression, |name| {
        !["RAND", "RANDOM", "SHUFFLE", "UUID", "OBJECTID"]
            .iter()
            .any(|f| name.eq_ignore_ascii_case(f))
    })
}

fn pushdown_functions_allowed(expression: &Expr, allowed: fn(&str) -> bool) -> bool {
    let visit = |child: &Expr| pushdown_functions_allowed(child, allowed);
    match expression {
        Expr::Column(_) | Expr::Literal(_) => true,
        Expr::BinaryOp { left, right, .. } | Expr::And(left, right) | Expr::Or(left, right) => {
            visit(left) && visit(right)
        }
        Expr::IsNull(inner)
        | Expr::IsNotNull(inner)
        | Expr::Not(inner)
        | Expr::Alias { expr: inner, .. }
        | Expr::Cast { expr: inner, .. }
        | Expr::Extract { expr: inner, .. } => visit(inner),
        Expr::Case {
            operand,
            when_then,
            else_expr,
        } => {
            operand.as_deref().is_none_or(visit)
                && when_then
                    .iter()
                    .all(|(when, then)| visit(when) && visit(then))
                && else_expr.as_deref().is_none_or(visit)
        }
        Expr::Like { expr, pattern, .. } => visit(expr) && visit(pattern),
        Expr::Between {
            expr, low, high, ..
        } => visit(expr) && visit(low) && visit(high),
        Expr::InList { expr, list, .. } => visit(expr) && list.iter().all(visit),
        Expr::Function { name, args } if allowed(name) => args.iter().all(visit),
        Expr::Function { .. } | Expr::WindowFunction { .. } | Expr::Star => false,
    }
}

fn predicate_uses_only_group_expressions(predicate: &Expr, group_by: &[Expr]) -> bool {
    if !deterministic_pushdown_expr(predicate) {
        return false;
    }
    fn visit(expression: &Expr, group_by: &[Expr]) -> bool {
        if group_by
            .iter()
            .any(|key| key == expression && deterministic_pushdown_expr(key))
        {
            return true;
        }
        match expression {
            Expr::Column(_) | Expr::Star | Expr::Function { .. } | Expr::WindowFunction { .. } => {
                false
            }
            Expr::Literal(_) => true,
            Expr::BinaryOp { left, right, .. } | Expr::And(left, right) | Expr::Or(left, right) => {
                visit(left, group_by) && visit(right, group_by)
            }
            Expr::IsNull(inner)
            | Expr::IsNotNull(inner)
            | Expr::Not(inner)
            | Expr::Alias { expr: inner, .. }
            | Expr::Cast { expr: inner, .. }
            | Expr::Extract { expr: inner, .. } => visit(inner, group_by),
            Expr::Case {
                operand,
                when_then,
                else_expr,
            } => {
                operand
                    .as_deref()
                    .is_none_or(|value| visit(value, group_by))
                    && when_then
                        .iter()
                        .all(|(when, then)| visit(when, group_by) && visit(then, group_by))
                    && else_expr
                        .as_deref()
                        .is_none_or(|value| visit(value, group_by))
            }
            Expr::Like { expr, pattern, .. } => visit(expr, group_by) && visit(pattern, group_by),
            Expr::Between {
                expr, low, high, ..
            } => visit(expr, group_by) && visit(low, group_by) && visit(high, group_by),
            Expr::InList { expr, list, .. } => {
                visit(expr, group_by) && list.iter().all(|item| visit(item, group_by))
            }
        }
    }
    visit(predicate, group_by)
}

fn insert_unique(names: &mut HashMap<String, Expr>, output: &str, source: Expr) -> Option<()> {
    if names.insert(output.to_owned(), source).is_some() {
        return None;
    }
    Some(())
}

fn rewrite_columns(expr: &Expr, names: &HashMap<String, Expr>) -> Option<Expr> {
    match expr {
        Expr::Column(name) => names.get(name).cloned(),
        Expr::Literal(value) => Some(Expr::Literal(value.clone())),
        Expr::BinaryOp { left, op, right } => Some(Expr::BinaryOp {
            left: Box::new(rewrite_columns(left, names)?),
            op: *op,
            right: Box::new(rewrite_columns(right, names)?),
        }),
        Expr::IsNull(expr) => Some(Expr::IsNull(Box::new(rewrite_columns(expr, names)?))),
        Expr::IsNotNull(expr) => Some(Expr::IsNotNull(Box::new(rewrite_columns(expr, names)?))),
        Expr::Not(expr) => Some(Expr::Not(Box::new(rewrite_columns(expr, names)?))),
        Expr::And(left, right) => Some(Expr::And(
            Box::new(rewrite_columns(left, names)?),
            Box::new(rewrite_columns(right, names)?),
        )),
        Expr::Or(left, right) => Some(Expr::Or(
            Box::new(rewrite_columns(left, names)?),
            Box::new(rewrite_columns(right, names)?),
        )),
        Expr::Like {
            expr,
            pattern,
            negated,
            case_insensitive,
        } => Some(Expr::Like {
            expr: Box::new(rewrite_columns(expr, names)?),
            pattern: Box::new(rewrite_columns(pattern, names)?),
            negated: *negated,
            case_insensitive: *case_insensitive,
        }),
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => Some(Expr::Between {
            expr: Box::new(rewrite_columns(expr, names)?),
            low: Box::new(rewrite_columns(low, names)?),
            high: Box::new(rewrite_columns(high, names)?),
            negated: *negated,
        }),
        Expr::InList {
            expr,
            list,
            negated,
        } => {
            let e = rewrite_columns(expr, names)?;
            let items: Option<Vec<Expr>> = list.iter().map(|i| rewrite_columns(i, names)).collect();
            Some(Expr::InList {
                expr: Box::new(e),
                list: items?,
                negated: *negated,
            })
        }
        Expr::Cast { expr, data_type } => Some(Expr::Cast {
            expr: Box::new(rewrite_columns(expr, names)?),
            data_type: data_type.clone(),
        }),
        Expr::Case {
            operand,
            when_then,
            else_expr,
        } => {
            let op = operand
                .as_ref()
                .and_then(|e| rewrite_columns(e, names).map(Box::new));
            let wt: Option<Vec<(Expr, Expr)>> = when_then
                .iter()
                .map(|(w, t)| Some((rewrite_columns(w, names)?, rewrite_columns(t, names)?)))
                .collect();
            let el = else_expr
                .as_ref()
                .and_then(|e| rewrite_columns(e, names).map(Box::new));
            Some(Expr::Case {
                operand: op,
                when_then: wt?,
                else_expr: el,
            })
        }
        Expr::Extract { field, expr } => Some(Expr::Extract {
            field: *field,
            expr: Box::new(rewrite_columns(expr, names)?),
        }),
        Expr::Function { .. } | Expr::Star | Expr::Alias { .. } | Expr::WindowFunction { .. } => {
            None
        }
    }
}

fn comparison(left: &Expr, op: BinaryOp, right: &Expr) -> Option<StoragePredicate> {
    let compare_op = to_compare_op(op)?;
    match (left, right) {
        (Expr::Column(column), Expr::Literal(value)) if !matches!(value, ScalarValue::Null) => {
            Some(StoragePredicate::Compare {
                column: column.clone(),
                op: compare_op,
                value: value.clone(),
            })
        }
        (Expr::Literal(value), Expr::Column(column)) if !matches!(value, ScalarValue::Null) => {
            Some(StoragePredicate::Compare {
                column: column.clone(),
                op: reverse_compare_op(compare_op),
                value: value.clone(),
            })
        }
        _ => None,
    }
}

fn to_compare_op(op: BinaryOp) -> Option<CompareOp> {
    match op {
        BinaryOp::Eq => Some(CompareOp::Eq),
        BinaryOp::Ne => Some(CompareOp::Ne),
        BinaryOp::Lt => Some(CompareOp::Lt),
        BinaryOp::Le => Some(CompareOp::Le),
        BinaryOp::Gt => Some(CompareOp::Gt),
        BinaryOp::Ge => Some(CompareOp::Ge),
        BinaryOp::Plus
        | BinaryOp::Minus
        | BinaryOp::Multiply
        | BinaryOp::TrinoMultiply
        | BinaryOp::Divide
        | BinaryOp::Modulo
        | BinaryOp::StringConcat => None,
    }
}

fn reverse_compare_op(op: CompareOp) -> CompareOp {
    match op {
        CompareOp::Eq => CompareOp::Eq,
        CompareOp::Ne => CompareOp::Ne,
        CompareOp::Lt => CompareOp::Gt,
        CompareOp::Le => CompareOp::Ge,
        CompareOp::Gt => CompareOp::Lt,
        CompareOp::Ge => CompareOp::Le,
    }
}

fn column_name(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Column(column) => Some(column.clone()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaveon_sql::logical_plan::AggregateExpr;

    fn column(name: &str) -> Expr {
        Expr::Column(name.to_owned())
    }
    fn int(value: i64) -> Expr {
        Expr::Literal(ScalarValue::Int64(value))
    }
    fn compare(left: Expr, op: BinaryOp, right: Expr) -> Expr {
        Expr::BinaryOp {
            left: Box::new(left),
            op,
            right: Box::new(right),
        }
    }
    fn scan() -> LogicalPlan {
        LogicalPlan::Scan {
            table: "orders".to_owned(),
            alias: None,
            columns: None,
        }
    }

    #[test]
    fn propagates_inner_join_literal_filter_across_equality_key() {
        let join = LogicalPlan::Join {
            left: Box::new(LogicalPlan::Scan {
                table: "events".into(),
                alias: Some("l".into()),
                columns: None,
            }),
            right: Box::new(LogicalPlan::Scan {
                table: "lookup".into(),
                alias: Some("r".into()),
                columns: None,
            }),
            join_type: JoinType::Inner,
            condition: Some(compare(column("r.id"), BinaryOp::Eq, column("l.id"))),
            assert_single_match: false,
            using_columns: None,
            distribution: kaveon_sql::logical_plan::JoinDistribution::Partitioned,
        };
        let plan = LogicalPlan::Filter {
            input: Box::new(join),
            predicate: compare(column("l.id"), BinaryOp::Eq, int(7)),
        };

        let LogicalPlan::Join { left, right, .. } = push_filter_down(plan) else {
            panic!("filter should remain attached to the join inputs");
        };
        assert!(matches!(
            *left,
            LogicalPlan::Filter { ref predicate, .. }
                if equality_column_literal(std::slice::from_ref(predicate), "id")
                    == Some(ScalarValue::Int64(7))
        ));
        assert!(matches!(
            *right,
            LogicalPlan::Filter { ref predicate, .. }
                if equality_column_literal(std::slice::from_ref(predicate), "id")
                    == Some(ScalarValue::Int64(7))
        ));
    }

    #[test]
    fn propagates_bounded_inner_join_in_filter_across_equality_key() {
        let join = LogicalPlan::Join {
            left: Box::new(LogicalPlan::Scan {
                table: "events".into(),
                alias: Some("l".into()),
                columns: None,
            }),
            right: Box::new(LogicalPlan::Scan {
                table: "lookup".into(),
                alias: Some("r".into()),
                columns: None,
            }),
            join_type: JoinType::Inner,
            condition: Some(compare(column("l.id"), BinaryOp::Eq, column("r.id"))),
            assert_single_match: false,
            using_columns: None,
            distribution: kaveon_sql::logical_plan::JoinDistribution::Partitioned,
        };
        let plan = LogicalPlan::Filter {
            input: Box::new(join),
            predicate: Expr::InList {
                expr: Box::new(column("l.id")),
                list: vec![int(3), int(7), int(11)],
                negated: false,
            },
        };
        let LogicalPlan::Join { right, .. } = push_filter_down(plan) else {
            panic!("filter should remain attached to the join inputs");
        };
        assert!(matches!(
            *right,
            LogicalPlan::Filter { predicate: Expr::InList { expr, list, negated: false }, .. }
                if matches!(expr.as_ref(), Expr::Column(name) if name == "id")
                    && list.len() == 3
        ));
    }

    #[test]
    fn converts_column_literal_comparison() {
        let predicate = to_storage_predicate(&compare(column("amount"), BinaryOp::Ge, int(10)));
        match predicate {
            Some(StoragePredicate::Compare {
                column,
                op: CompareOp::Ge,
                value: ScalarValue::Int64(10),
            }) => assert_eq!(column, "amount"),
            other => panic!("unexpected predicate: {other:?}"),
        }
    }

    #[test]
    fn reverses_literal_column_comparison() {
        let predicate = to_storage_predicate(&compare(int(10), BinaryOp::Lt, column("amount")));
        assert!(matches!(
            predicate,
            Some(StoragePredicate::Compare {
                op: CompareOp::Gt,
                ..
            })
        ));
    }

    #[test]
    fn converts_boolean_and_null_predicates() {
        let expression = Expr::Or(
            Box::new(Expr::And(
                Box::new(compare(column("amount"), BinaryOp::Gt, int(10))),
                Box::new(Expr::IsNotNull(Box::new(column("region")))),
            )),
            Box::new(Expr::Not(Box::new(Expr::IsNull(Box::new(column(
                "customer",
            )))))),
        );
        assert!(
            matches!(to_storage_predicate(&expression), Some(StoragePredicate::Or(predicates)) if predicates.len() == 2)
        );
    }

    #[test]
    fn rejects_unsupported_or_partially_supported_expressions() {
        let arithmetic = compare(
            compare(column("amount"), BinaryOp::Plus, int(1)),
            BinaryOp::Gt,
            int(10),
        );
        let partial_or = Expr::Or(
            Box::new(compare(column("amount"), BinaryOp::Gt, int(10))),
            Box::new(arithmetic.clone()),
        );
        let null_comparison = compare(
            column("amount"),
            BinaryOp::Eq,
            Expr::Literal(ScalarValue::Null),
        );
        assert!(to_storage_predicate(&arithmetic).is_none());
        assert!(to_storage_predicate(&partial_or).is_none());
        assert!(to_storage_predicate(&null_comparison).is_none());
        assert!(to_storage_predicate(&compare(column("a"), BinaryOp::Eq, column("b"))).is_none());
    }

    #[test]
    fn retains_safe_conjunct_when_other_conjunct_is_unsupported() {
        let supported = compare(column("amount"), BinaryOp::Gt, int(10));
        let unsupported = compare(
            compare(column("amount"), BinaryOp::Plus, int(1)),
            BinaryOp::Lt,
            int(100),
        );
        let predicate =
            to_storage_predicate(&Expr::And(Box::new(supported), Box::new(unsupported)));
        assert!(matches!(
            predicate,
            Some(StoragePredicate::Compare {
                column,
                op: CompareOp::Gt,
                ..
            }) if column == "amount"
        ));
    }

    #[test]
    fn exact_storage_predicate_refuses_partial_conjuncts() {
        let supported = compare(column("amount"), BinaryOp::Gt, int(10));
        let unsupported = compare(
            compare(column("amount"), BinaryOp::Plus, int(1)),
            BinaryOp::Lt,
            int(100),
        );
        let partial = Expr::And(Box::new(supported.clone()), Box::new(unsupported));

        assert!(to_storage_predicate(&partial).is_some());
        assert!(to_exact_storage_predicate(&partial).is_none());
        assert!(to_exact_storage_predicate(&supported).is_some());
    }

    #[test]
    fn pushes_filter_through_sort_to_scan_boundary() {
        let plan = LogicalPlan::Filter {
            input: Box::new(LogicalPlan::Sort {
                input: Box::new(scan()),
                order_by: vec![(column("amount"), false, true)],
            }),
            predicate: compare(column("amount"), BinaryOp::Gt, int(10)),
        };
        match push_filter_down(plan) {
            LogicalPlan::Sort { input, .. } => match *input {
                LogicalPlan::Filter { input, .. } => {
                    assert!(matches!(*input, LogicalPlan::Scan { .. }))
                }
                other => panic!("expected filter below sort, got {other:?}"),
            },
            other => panic!("expected sort root, got {other:?}"),
        }
    }

    #[test]
    fn pushes_filter_through_direct_projection_and_rewrites_alias() {
        let plan = LogicalPlan::Filter {
            input: Box::new(LogicalPlan::Project {
                input: Box::new(scan()),
                columns: vec![Expr::Alias {
                    expr: Box::new(column("amount")),
                    name: "total".to_owned(),
                }],
            }),
            predicate: compare(column("total"), BinaryOp::Gt, int(10)),
        };
        match push_filter_down(plan) {
            LogicalPlan::Project { input, .. } => match *input {
                LogicalPlan::Filter { predicate, input } => {
                    assert!(matches!(*input, LogicalPlan::Scan { .. }));
                    assert!(
                        matches!(predicate, Expr::BinaryOp { left, .. } if matches!(*left, Expr::Column(ref name) if name == "amount"))
                    );
                }
                other => panic!("expected filter below project, got {other:?}"),
            },
            other => panic!("expected project root, got {other:?}"),
        }
    }

    #[test]
    fn preserves_filter_above_computed_projection() {
        let project = LogicalPlan::Project {
            input: Box::new(scan()),
            columns: vec![Expr::Alias {
                expr: Box::new(compare(column("amount"), BinaryOp::Plus, int(1))),
                name: "adjusted".to_owned(),
            }],
        };
        let plan = LogicalPlan::Filter {
            input: Box::new(project),
            predicate: compare(column("adjusted"), BinaryOp::Gt, int(10)),
        };
        assert!(
            matches!(push_filter_down(plan), LogicalPlan::Filter { input, .. } if matches!(*input, LogicalPlan::Project { .. }))
        );
    }

    #[test]
    fn pushes_group_key_filter_below_aggregate_but_keeps_aggregate_filter_above() {
        let aggregate = LogicalPlan::Aggregate {
            input: Box::new(aliased("events", "e")),
            group_by: vec![column("e.region")],
            aggregates: vec![AggregateExpr::Count {
                expr: Expr::Star,
                distinct: false,
            }],
        };
        let group_filter = compare(
            column("e.region"),
            BinaryOp::Eq,
            Expr::Literal(ScalarValue::Utf8("west".into())),
        );
        let aggregate_filter = compare(column("count"), BinaryOp::Gt, int(2));
        let plan = LogicalPlan::Filter {
            input: Box::new(aggregate),
            predicate: Expr::And(Box::new(group_filter), Box::new(aggregate_filter.clone())),
        };

        let LogicalPlan::Filter { input, predicate } = push_filter_down(plan) else {
            panic!("aggregate-output filter must remain above the aggregate")
        };
        assert_eq!(predicate, aggregate_filter);
        let LogicalPlan::Aggregate { input, .. } = *input else {
            panic!("aggregate must remain below the aggregate-output filter")
        };
        let LogicalPlan::Filter { input, predicate } = *input else {
            panic!("group-key predicate should be pushed into aggregate input")
        };
        assert!(matches!(*input, LogicalPlan::Scan { .. }));
        assert!(
            matches!(predicate, Expr::BinaryOp { left, .. } if matches!(*left, Expr::Column(ref name) if name == "region"))
        );
    }

    #[test]
    fn pushes_aliased_group_key_filter_through_projection_but_keeps_measure_filter() {
        let aggregate = LogicalPlan::Aggregate {
            input: Box::new(scan()),
            group_by: vec![column("region")],
            aggregates: vec![AggregateExpr::Count {
                expr: Expr::Star,
                distinct: false,
            }],
        };
        let projected = LogicalPlan::Project {
            input: Box::new(aggregate),
            columns: vec![
                Expr::Alias {
                    expr: Box::new(column("region")),
                    name: "area".to_owned(),
                },
                Expr::Alias {
                    expr: Box::new(column("count")),
                    name: "n".to_owned(),
                },
            ],
        };
        let group_filter = compare(
            column("area"),
            BinaryOp::Eq,
            Expr::Literal(ScalarValue::Utf8("west".into())),
        );
        let measure_filter = compare(column("n"), BinaryOp::Gt, int(2));
        let plan = LogicalPlan::Filter {
            input: Box::new(projected),
            predicate: Expr::And(Box::new(group_filter), Box::new(measure_filter.clone())),
        };

        let LogicalPlan::Project { input, .. } = push_filter_down(plan) else {
            panic!("projection should remain the output boundary")
        };
        let LogicalPlan::Filter { input, predicate } = *input else {
            panic!("aggregate-output predicate must remain above the aggregate")
        };
        assert!(
            matches!(predicate, Expr::BinaryOp { left, .. } if matches!(*left, Expr::Column(ref name) if name == "count"))
        );
        let LogicalPlan::Aggregate { input, .. } = *input else {
            panic!("aggregate must remain below the measure predicate")
        };
        let LogicalPlan::Filter { input, predicate } = *input else {
            panic!("aliased group predicate should pass through to the aggregate input")
        };
        assert!(matches!(*input, LogicalPlan::Scan { .. }));
        assert!(
            matches!(predicate, Expr::BinaryOp { left, .. } if matches!(*left, Expr::Column(ref name) if name == "region"))
        );
    }

    #[test]
    fn pushes_deterministic_expression_group_alias_filter_below_aggregate() {
        let group_key = compare(column("amount"), BinaryOp::Plus, int(1));
        let aggregate_input = LogicalPlan::Project {
            input: Box::new(scan()),
            columns: vec![Expr::Alias {
                expr: Box::new(group_key.clone()),
                name: "__kaveon_group_0".to_owned(),
            }],
        };
        let aggregate = LogicalPlan::Aggregate {
            input: Box::new(aggregate_input),
            group_by: vec![column("__kaveon_group_0")],
            aggregates: vec![AggregateExpr::Count {
                expr: Expr::Star,
                distinct: false,
            }],
        };
        let projected = LogicalPlan::Project {
            input: Box::new(aggregate),
            columns: vec![
                Expr::Alias {
                    expr: Box::new(column("__kaveon_group_0")),
                    name: "adjusted".to_owned(),
                },
                Expr::Alias {
                    expr: Box::new(column("count")),
                    name: "n".to_owned(),
                },
            ],
        };
        let key_filter = compare(column("adjusted"), BinaryOp::Gt, int(10));
        let measure_filter = compare(column("n"), BinaryOp::Gt, int(2));
        let plan = LogicalPlan::Filter {
            input: Box::new(projected),
            predicate: Expr::And(Box::new(key_filter), Box::new(measure_filter.clone())),
        };

        let LogicalPlan::Project { input, .. } = push_filter_down(plan) else {
            panic!("output projection should remain the root")
        };
        let LogicalPlan::Filter { input, predicate } = *input else {
            panic!("aggregate-output predicate must remain above the aggregate")
        };
        assert_eq!(predicate, compare(column("count"), BinaryOp::Gt, int(2)));
        let LogicalPlan::Aggregate { input, .. } = *input else {
            panic!("aggregate should remain below its output predicate")
        };
        let LogicalPlan::Project { input, .. } = *input else {
            panic!("group-key projection should remain below the aggregate")
        };
        let LogicalPlan::Filter { input, predicate } = *input else {
            panic!("computed grouping-key filter should reach the source")
        };
        assert!(matches!(*input, LogicalPlan::Scan { .. }));
        assert!(matches!(
            predicate,
            Expr::BinaryOp { left, op: BinaryOp::Gt, .. }
                if *left == compare(column("amount"), BinaryOp::Plus, int(1))
        ));
    }

    #[test]
    fn does_not_push_computed_group_alias_when_key_contains_function() {
        let group_key = Expr::Function {
            name: "unknown_volatile_function".to_owned(),
            args: vec![column("amount")],
        };
        let aggregate = LogicalPlan::Aggregate {
            input: Box::new(LogicalPlan::Project {
                input: Box::new(scan()),
                columns: vec![Expr::Alias {
                    expr: Box::new(group_key),
                    name: "__kaveon_group_0".to_owned(),
                }],
            }),
            group_by: vec![column("__kaveon_group_0")],
            aggregates: vec![AggregateExpr::Count {
                expr: Expr::Star,
                distinct: false,
            }],
        };
        let projected = LogicalPlan::Project {
            input: Box::new(aggregate),
            columns: vec![Expr::Alias {
                expr: Box::new(column("__kaveon_group_0")),
                name: "group_value".to_owned(),
            }],
        };
        let plan = LogicalPlan::Filter {
            input: Box::new(projected),
            predicate: compare(column("group_value"), BinaryOp::Gt, int(10)),
        };

        let LogicalPlan::Project { input, .. } = push_filter_down(plan) else {
            panic!("output projection should remain the root")
        };
        let LogicalPlan::Aggregate { input, .. } = *input else {
            panic!("aggregate should remain below the projection")
        };
        assert!(matches!(
            *input,
            LogicalPlan::Filter { input, .. }
                if matches!(*input, LogicalPlan::Project { input: ref source, .. }
                    if matches!(source.as_ref(), LogicalPlan::Scan { .. }))
        ));
    }

    #[test]
    fn random_group_predicates_stay_above_aggregate_while_safe_terms_move() {
        for name in ["RAND", "RANDOM"] {
            let draw = Expr::Function {
                name: name.into(),
                args: vec![],
            };
            let volatile = compare(column("amount"), BinaryOp::Gt, draw);
            let safe = compare(column("amount"), BinaryOp::Gt, int(0));
            let plan = LogicalPlan::Filter {
                input: Box::new(LogicalPlan::Aggregate {
                    input: Box::new(scan()),
                    group_by: vec![column("amount")],
                    aggregates: vec![],
                }),
                predicate: conjunction(vec![volatile.clone(), safe.clone()]),
            };
            let LogicalPlan::Filter { predicate, input } = push_filter_down(plan) else {
                panic!("random comparison must run once per group");
            };
            assert_eq!(predicate, volatile);
            let LogicalPlan::Aggregate { input, .. } = *input else {
                panic!("expected aggregate");
            };
            assert_eq!(filtered_scan(&input).unwrap().0, &safe);
        }
    }

    #[test]
    fn nested_shuffle_stays_above_join_while_safe_terms_move() {
        let shuffled = Expr::Function {
            name: "SHUFFLE".into(),
            args: vec![column("t.items")],
        };
        let volatile = Expr::IsNotNull(Box::new(Expr::Function {
            name: "ELEMENT_AT".into(),
            args: vec![shuffled, int(1)],
        }));
        let plan = LogicalPlan::Filter {
            input: Box::new(join(
                aliased("orders", "t"),
                aliased("users", "u"),
                JoinType::Inner,
            )),
            predicate: conjunction(vec![
                volatile.clone(),
                compare(column("t.amount"), BinaryOp::Gt, int(0)),
            ]),
        };
        let LogicalPlan::Filter { predicate, input } = push_filter_down(plan) else {
            panic!("shuffle must run once per joined row");
        };
        assert_eq!(predicate, volatile);
        let LogicalPlan::Join { left, .. } = *input else {
            panic!("expected join");
        };
        assert_eq!(
            filtered_scan(&left).unwrap().0,
            &compare(column("amount"), BinaryOp::Gt, int(0))
        );
    }

    #[test]
    fn keeps_aggregate_output_filter_above_projection_and_aggregate() {
        let aggregate = LogicalPlan::Aggregate {
            input: Box::new(scan()),
            group_by: vec![column("region")],
            aggregates: vec![AggregateExpr::Count {
                expr: Expr::Star,
                distinct: false,
            }],
        };
        let projected = LogicalPlan::Project {
            input: Box::new(aggregate),
            columns: vec![Expr::Alias {
                expr: Box::new(column("count")),
                name: "n".to_owned(),
            }],
        };
        let plan = LogicalPlan::Filter {
            input: Box::new(projected),
            predicate: compare(column("n"), BinaryOp::Gt, int(2)),
        };

        assert!(matches!(
            push_filter_down(plan),
            LogicalPlan::Project { input, .. }
                if matches!(*input, LogicalPlan::Filter { input: ref aggregate, .. }
                    if matches!(aggregate.as_ref(), LogicalPlan::Aggregate { input: source, .. }
                        if matches!(source.as_ref(), LogicalPlan::Scan { .. })))
        ));
    }

    #[test]
    fn does_not_push_group_predicate_through_global_aggregate() {
        let aggregate = LogicalPlan::Aggregate {
            input: Box::new(scan()),
            group_by: vec![],
            aggregates: vec![AggregateExpr::Count {
                expr: Expr::Star,
                distinct: false,
            }],
        };
        let plan = LogicalPlan::Filter {
            input: Box::new(aggregate),
            predicate: compare(column("count"), BinaryOp::Gt, int(0)),
        };

        assert!(matches!(
            push_filter_down(plan),
            LogicalPlan::Filter { input, .. } if matches!(*input, LogicalPlan::Aggregate { input: ref aggregate_input, .. } if matches!(aggregate_input.as_ref(), LogicalPlan::Scan { .. }))
        ));
    }

    #[test]
    fn does_not_cross_limit_or_aggregate_boundaries() {
        let predicate = compare(column("amount"), BinaryOp::Gt, int(10));
        let limited = LogicalPlan::Filter {
            input: Box::new(LogicalPlan::Limit {
                input: Box::new(scan()),
                count: 5,
            }),
            predicate: predicate.clone(),
        };
        let aggregate = LogicalPlan::Filter {
            input: Box::new(LogicalPlan::Aggregate {
                input: Box::new(scan()),
                group_by: vec![column("region")],
                aggregates: Vec::new(),
            }),
            predicate,
        };
        assert!(
            matches!(push_filter_down(limited), LogicalPlan::Filter { input, .. } if matches!(*input, LogicalPlan::Limit { .. }))
        );
        assert!(
            matches!(push_filter_down(aggregate), LogicalPlan::Filter { input, .. } if matches!(*input, LogicalPlan::Aggregate { .. }))
        );
    }

    #[test]
    fn merges_adjacent_filters_without_dropping_residual_evaluation() {
        let plan = LogicalPlan::Filter {
            input: Box::new(LogicalPlan::Filter {
                input: Box::new(scan()),
                predicate: compare(column("amount"), BinaryOp::Gt, int(10)),
            }),
            predicate: Expr::IsNotNull(Box::new(column("region"))),
        };
        match push_filter_down(plan) {
            LogicalPlan::Filter { predicate, input } => {
                assert!(matches!(*input, LogicalPlan::Scan { .. }));
                assert!(matches!(predicate, Expr::And(_, _)));
            }
            other => panic!("expected one residual filter, got {other:?}"),
        }
    }

    #[test]
    fn converts_in_list_to_storage_predicate() {
        let expr = Expr::InList {
            expr: Box::new(column("status")),
            list: vec![
                Expr::Literal(ScalarValue::Utf8("active".into())),
                Expr::Literal(ScalarValue::Utf8("pending".into())),
            ],
            negated: false,
        };
        match to_storage_predicate(&expr) {
            Some(StoragePredicate::In { column, values }) => {
                assert_eq!(column, "status");
                assert_eq!(values.len(), 2);
            }
            other => panic!("expected In predicate, got {other:?}"),
        }
    }

    #[test]
    fn converts_like_with_a_literal_pattern_to_storage_predicate() {
        let like = |negated: bool, case_insensitive: bool| Expr::Like {
            expr: Box::new(column("url")),
            pattern: Box::new(Expr::Literal(ScalarValue::Utf8("%google%".into()))),
            negated,
            case_insensitive,
        };
        assert_eq!(
            to_storage_predicate(&like(false, false)),
            Some(StoragePredicate::Like {
                column: "url".into(),
                pattern: "%google%".into(),
                negated: false,
                case_insensitive: false,
            })
        );
        assert_eq!(
            to_storage_predicate(&like(true, true)),
            Some(StoragePredicate::Like {
                column: "url".into(),
                pattern: "%google%".into(),
                negated: true,
                case_insensitive: true,
            })
        );
        // A pattern that is not a literal, or a subject that is not a
        // column, has no storage form.
        let computed = Expr::Like {
            expr: Box::new(column("url")),
            pattern: Box::new(column("other")),
            negated: false,
            case_insensitive: false,
        };
        assert_eq!(to_storage_predicate(&computed), None);
    }

    #[test]
    fn a_negated_conjunction_is_translated_exactly_or_not_at_all() {
        let pushable = compare(column("a"), BinaryOp::Eq, int(1));
        let opaque = Expr::Function {
            name: "length".into(),
            args: vec![column("b")],
        };
        // Outside NOT, the opaque conjunct is dropped: the result is weaker
        // than the filter, which is what a reader may act on.
        let conjunction = Expr::And(Box::new(pushable.clone()), Box::new(opaque.clone()));
        assert!(matches!(
            to_storage_predicate(&conjunction),
            Some(StoragePredicate::Compare { .. })
        ));
        // Under NOT, dropping it would negate a weaker predicate and reject
        // rows the filter keeps (a = 1, length(b) false), so nothing is
        // pushed.
        let negated = Expr::Not(Box::new(conjunction));
        assert_eq!(to_storage_predicate(&negated), None);
        // NOT over a fully translatable conjunction is pushed whole.
        let both = Expr::Not(Box::new(Expr::And(
            Box::new(pushable.clone()),
            Box::new(compare(column("c"), BinaryOp::Gt, int(2))),
        )));
        match to_storage_predicate(&both) {
            Some(StoragePredicate::Not(inner)) => {
                assert!(matches!(*inner, StoragePredicate::And(ref parts) if parts.len() == 2));
            }
            other => panic!("expected NOT over AND, got {other:?}"),
        }
        // NOT nested under OR keeps the exactness requirement.
        let nested = Expr::Or(
            Box::new(pushable),
            Box::new(Expr::Not(Box::new(Expr::And(
                Box::new(compare(column("c"), BinaryOp::Gt, int(2))),
                Box::new(opaque),
            )))),
        );
        assert_eq!(to_storage_predicate(&nested), None);
    }

    #[test]
    fn converts_between_to_storage_predicate() {
        let expr = Expr::Between {
            expr: Box::new(column("amount")),
            low: Box::new(int(10)),
            high: Box::new(int(100)),
            negated: false,
        };
        assert!(matches!(
            to_storage_predicate(&expr),
            Some(StoragePredicate::And(_))
        ));
    }

    fn aliased(table: &str, alias: &str) -> LogicalPlan {
        LogicalPlan::Scan {
            table: format!("cat.schema.{table}"),
            alias: Some(alias.to_owned()),
            columns: None,
        }
    }
    fn join(left: LogicalPlan, right: LogicalPlan, join_type: JoinType) -> LogicalPlan {
        LogicalPlan::Join {
            left: Box::new(left),
            right: Box::new(right),
            join_type,
            condition: Some(compare(
                column("t.user_id"),
                BinaryOp::Eq,
                column("u.user_id"),
            )),
            assert_single_match: false,
            using_columns: None,
            distribution: kaveon_sql::logical_plan::JoinDistribution::Partitioned,
        }
    }
    fn cross_join(left: LogicalPlan, right: LogicalPlan) -> LogicalPlan {
        LogicalPlan::Join {
            left: Box::new(left),
            right: Box::new(right),
            join_type: JoinType::Cross,
            condition: None,
            assert_single_match: false,
            using_columns: None,
            distribution: kaveon_sql::logical_plan::JoinDistribution::Partitioned,
        }
    }
    fn conjunction(expressions: Vec<Expr>) -> Expr {
        conjoin(expressions).expect("at least one expression")
    }
    fn filtered_scan(plan: &LogicalPlan) -> Option<(&Expr, &LogicalPlan)> {
        match plan {
            LogicalPlan::Filter { input, predicate }
                if matches!(**input, LogicalPlan::Scan { .. }) =>
            {
                Some((predicate, input))
            }
            _ => None,
        }
    }
    fn scan_columns<'a>(plan: &'a LogicalPlan, scans: &mut Vec<&'a Option<Vec<String>>>) {
        match plan {
            LogicalPlan::Scan { columns, .. } => scans.push(columns),
            LogicalPlan::Project { input, .. }
            | LogicalPlan::Filter { input, .. }
            | LogicalPlan::Sort { input, .. }
            | LogicalPlan::Limit { input, .. }
            | LogicalPlan::Offset { input, .. } => scan_columns(input, scans),
            LogicalPlan::Join { left, right, .. } | LogicalPlan::SemiJoin { left, right, .. } => {
                scan_columns(left, scans);
                scan_columns(right, scans);
            }
            _ => {}
        }
    }

    #[test]
    fn strips_the_relation_qualifier_at_the_scan() {
        let plan = LogicalPlan::Filter {
            input: Box::new(aliased("events", "t")),
            predicate: Expr::And(
                Box::new(compare(column("t.day"), BinaryOp::Eq, int(7))),
                Box::new(Expr::Function {
                    name: "UPPER".to_owned(),
                    args: vec![column("t.surface")],
                }),
            ),
        };
        let pushed = push_filter_down(plan);
        let (predicate, _) = filtered_scan(&pushed).expect("filter over scan");
        assert_eq!(
            *predicate,
            Expr::And(
                Box::new(compare(column("day"), BinaryOp::Eq, int(7))),
                Box::new(Expr::Function {
                    name: "UPPER".to_owned(),
                    args: vec![column("surface")],
                }),
            )
        );
        // The bare table name is a qualifier too; a foreign qualifier stays.
        let plan = LogicalPlan::Filter {
            input: Box::new(LogicalPlan::Scan {
                table: "cat.schema.events".to_owned(),
                alias: None,
                columns: None,
            }),
            predicate: compare(column("events.day"), BinaryOp::Eq, column("x.day")),
        };
        let pushed = push_filter_down(plan);
        let (predicate, _) = filtered_scan(&pushed).expect("filter over scan");
        assert_eq!(
            *predicate,
            compare(column("day"), BinaryOp::Eq, column("x.day"))
        );
    }

    #[test]
    fn splits_inner_join_filters_by_side_and_keeps_cross_side_conjuncts() {
        let plan = LogicalPlan::Filter {
            input: Box::new(join(
                aliased("events", "t"),
                aliased("users", "u"),
                JoinType::Inner,
            )),
            predicate: Expr::And(
                Box::new(Expr::And(
                    Box::new(compare(column("t.day"), BinaryOp::Eq, int(7))),
                    Box::new(compare(column("u.locale"), BinaryOp::Eq, int(1))),
                )),
                Box::new(Expr::And(
                    Box::new(compare(
                        column("t.country"),
                        BinaryOp::Ne,
                        column("u.country"),
                    )),
                    Box::new(compare(column("t.surface"), BinaryOp::Eq, int(2))),
                )),
            ),
        };
        let LogicalPlan::Filter { input, predicate } = push_filter_down(plan) else {
            panic!("cross-side conjunct stays above the join");
        };
        assert_eq!(
            predicate,
            compare(column("t.country"), BinaryOp::Ne, column("u.country"))
        );
        let LogicalPlan::Join { left, right, .. } = *input else {
            panic!("join below the residual filter");
        };
        let (left_predicate, _) = filtered_scan(&left).expect("left side filtered");
        assert_eq!(
            *left_predicate,
            Expr::And(
                Box::new(compare(column("day"), BinaryOp::Eq, int(7))),
                Box::new(compare(column("surface"), BinaryOp::Eq, int(2))),
            )
        );
        let (right_predicate, _) = filtered_scan(&right).expect("right side filtered");
        assert_eq!(
            *right_predicate,
            compare(column("locale"), BinaryOp::Eq, int(1))
        );
        // Projection pruning sees through the pushed filters to both scans.
        let pruned = push_projection_down(LogicalPlan::Project {
            input: Box::new(LogicalPlan::Filter {
                input: Box::new(LogicalPlan::Join {
                    left,
                    right,
                    join_type: JoinType::Inner,
                    condition: Some(compare(
                        column("t.user_id"),
                        BinaryOp::Eq,
                        column("u.user_id"),
                    )),
                    assert_single_match: false,
                    using_columns: None,
                    distribution: kaveon_sql::logical_plan::JoinDistribution::Partitioned,
                }),
                predicate,
            }),
            columns: vec![column("t.actions"), column("u.locale")],
        });
        let mut scans = Vec::new();
        scan_columns(&pruned, &mut scans);
        assert_eq!(
            scans,
            vec![
                &Some(vec![
                    "actions".to_owned(),
                    "country".to_owned(),
                    "day".to_owned(),
                    "surface".to_owned(),
                    "user_id".to_owned()
                ]),
                &Some(vec![
                    "country".to_owned(),
                    "locale".to_owned(),
                    "user_id".to_owned()
                ]),
            ]
        );
    }

    #[test]
    fn comma_join_equalities_become_inner_join_keys_and_residual_stays_above() {
        let plan = LogicalPlan::Filter {
            input: Box::new(cross_join(aliased("events", "e"), aliased("users", "u"))),
            predicate: conjunction(vec![
                compare(column("e.user_id"), BinaryOp::Eq, column("u.user_id")),
                compare(column("e.country"), BinaryOp::Ne, column("u.country")),
            ]),
        };

        let LogicalPlan::Filter { input, predicate } = push_filter_down(plan) else {
            panic!("non-equality cross-side predicate must remain a filter");
        };
        assert_eq!(
            predicate,
            compare(column("e.country"), BinaryOp::Ne, column("u.country"))
        );
        let LogicalPlan::Join {
            join_type,
            condition,
            ..
        } = *input
        else {
            panic!("the comma join becomes an equijoin");
        };
        assert_eq!(join_type, JoinType::Inner);
        assert_eq!(
            condition,
            Some(compare(
                column("e.user_id"),
                BinaryOp::Eq,
                column("u.user_id")
            ))
        );
    }

    #[test]
    fn comma_join_reorients_q17_equality_to_physical_inputs() {
        let plan = LogicalPlan::Filter {
            input: Box::new(cross_join(
                aliased("lineitem", "lineitem"),
                aliased("part", "part"),
            )),
            predicate: compare(
                column("part.p_partkey"),
                BinaryOp::Eq,
                column("lineitem.l_partkey"),
            ),
        };

        let LogicalPlan::Join {
            join_type,
            condition,
            ..
        } = push_filter_down(plan)
        else {
            panic!("the comma join becomes an equijoin");
        };
        assert_eq!(join_type, JoinType::Inner);
        assert_eq!(
            condition,
            Some(compare(
                column("lineitem.l_partkey"),
                BinaryOp::Eq,
                column("part.p_partkey"),
            ))
        );
    }

    #[test]
    fn repeated_equality_in_or_branches_becomes_join_key() {
        let equality = || {
            compare(
                column("part.p_partkey"),
                BinaryOp::Eq,
                column("lineitem.l_partkey"),
            )
        };
        let branch = |brand: &str, size: i64| {
            conjunction(vec![
                equality(),
                compare(
                    column("part.p_brand"),
                    BinaryOp::Eq,
                    Expr::Literal(ScalarValue::Utf8(brand.to_owned())),
                ),
                compare(column("part.p_size"), BinaryOp::Le, int(size)),
            ])
        };
        let plan = LogicalPlan::Filter {
            input: Box::new(cross_join(
                aliased("lineitem", "lineitem"),
                aliased("part", "part"),
            )),
            predicate: Expr::Or(
                Box::new(branch("Brand#12", 5)),
                Box::new(Expr::Or(
                    Box::new(branch("Brand#23", 10)),
                    Box::new(branch("Brand#34", 15)),
                )),
            ),
        };

        let LogicalPlan::Join {
            right,
            join_type,
            condition,
            ..
        } = push_filter_down(plan)
        else {
            panic!("the cross join becomes an equijoin");
        };
        assert_eq!(join_type, JoinType::Inner);
        assert_eq!(
            condition,
            Some(compare(
                column("lineitem.l_partkey"),
                BinaryOp::Eq,
                column("part.p_partkey"),
            ))
        );
        let (predicate, _) = filtered_scan(&right).expect("OR predicate is pushed to part scan");
        let Expr::Or(first, second) = predicate else {
            panic!("the branch predicates remain disjunctive");
        };
        assert!(matches!(**first, Expr::And(_, _)));
        assert!(matches!(**second, Expr::Or(_, _)));
    }

    #[test]
    fn q2_correlated_scalar_shape_converts_outer_comma_join_chain() {
        let outer = cross_join(
            cross_join(
                cross_join(
                    cross_join(aliased("part", "part"), aliased("supplier", "supplier")),
                    aliased("partsupp", "partsupp"),
                ),
                aliased("nation", "nation"),
            ),
            aliased("region", "region"),
        );
        let scalar = LogicalPlan::Project {
            input: Box::new(LogicalPlan::Aggregate {
                input: Box::new(aliased("partsupp", "subquery_partsupp")),
                group_by: vec![column("subquery_partsupp.ps_partkey")],
                aggregates: vec![AggregateExpr::Min(column(
                    "subquery_partsupp.ps_supplycost",
                ))],
            }),
            columns: vec![
                Expr::Alias {
                    expr: Box::new(column("min_supplycost")),
                    name: "__kaveon_scalar_0".into(),
                },
                Expr::Alias {
                    expr: Box::new(column("subquery_partsupp.ps_partkey")),
                    name: "__kaveon_corr_0".into(),
                },
            ],
        };
        let output_columns = vec![
            Expr::Alias {
                expr: Box::new(column("supplier.s_acctbal")),
                name: "s_acctbal".into(),
            },
            Expr::Alias {
                expr: Box::new(column("supplier.s_name")),
                name: "s_name".into(),
            },
            Expr::Alias {
                expr: Box::new(column("nation.n_name")),
                name: "n_name".into(),
            },
            Expr::Alias {
                expr: Box::new(column("part.p_partkey")),
                name: "p_partkey".into(),
            },
        ];
        let plan = LogicalPlan::Project {
            input: Box::new(LogicalPlan::Filter {
                input: Box::new(LogicalPlan::Join {
                    left: Box::new(outer),
                    right: Box::new(scalar),
                    join_type: JoinType::Left,
                    condition: Some(compare(
                        column("part.p_partkey"),
                        BinaryOp::Eq,
                        column("__kaveon_corr_0"),
                    )),
                    assert_single_match: true,
                    using_columns: None,
                    distribution: kaveon_sql::logical_plan::JoinDistribution::Partitioned,
                }),
                predicate: conjunction(vec![
                    compare(
                        column("part.p_partkey"),
                        BinaryOp::Eq,
                        column("partsupp.ps_partkey"),
                    ),
                    compare(
                        column("supplier.s_suppkey"),
                        BinaryOp::Eq,
                        column("partsupp.ps_suppkey"),
                    ),
                    compare(
                        column("supplier.s_nationkey"),
                        BinaryOp::Eq,
                        column("nation.n_nationkey"),
                    ),
                    compare(
                        column("nation.n_regionkey"),
                        BinaryOp::Eq,
                        column("region.r_regionkey"),
                    ),
                    compare(column("part.p_size"), BinaryOp::Eq, int(15)),
                    Expr::Like {
                        expr: Box::new(column("part.p_type")),
                        pattern: Box::new(Expr::Literal(ScalarValue::Utf8("%BRASS".into()))),
                        negated: false,
                        case_insensitive: false,
                    },
                    compare(
                        column("region.r_name"),
                        BinaryOp::Eq,
                        Expr::Literal(ScalarValue::Utf8("EUROPE".into())),
                    ),
                    compare(
                        column("partsupp.ps_supplycost"),
                        BinaryOp::Eq,
                        column("__kaveon_scalar_0"),
                    ),
                ]),
            }),
            columns: output_columns.clone(),
        };

        let LogicalPlan::Project { input, columns } = push_filter_down(plan) else {
            panic!("Q2 output projection must remain in place");
        };
        assert_eq!(columns, output_columns);
        let LogicalPlan::Filter { input, predicate } = *input else {
            panic!("the scalar comparison must remain above its LEFT JOIN");
        };
        assert_eq!(
            predicate,
            compare(
                column("partsupp.ps_supplycost"),
                BinaryOp::Eq,
                column("__kaveon_scalar_0"),
            )
        );
        let LogicalPlan::Join {
            left,
            right,
            join_type: JoinType::Left,
            condition: Some(condition),
            ..
        } = *input
        else {
            panic!("scalar attachment must remain a LEFT JOIN");
        };
        assert_eq!(
            condition,
            compare(
                column("part.p_partkey"),
                BinaryOp::Eq,
                column("__kaveon_corr_0")
            )
        );
        assert!(matches!(*right, LogicalPlan::Project { .. }));

        fn assert_join_chain(plan: &LogicalPlan, joins: &mut usize, crosses: &mut usize) {
            match plan {
                LogicalPlan::Join {
                    left,
                    right,
                    join_type,
                    condition,
                    ..
                } => {
                    match join_type {
                        JoinType::Inner => {
                            assert!(!join_equality_pairs(condition).is_empty());
                            *joins += 1;
                        }
                        JoinType::Cross => {
                            assert!(condition.is_none());
                            *crosses += 1;
                        }
                        other => panic!("unexpected join type in Q2 scan chain: {other:?}"),
                    }
                    assert_join_chain(left, joins, crosses);
                    assert_join_chain(right, joins, crosses);
                }
                LogicalPlan::Filter { input, .. } => assert_join_chain(input, joins, crosses),
                LogicalPlan::Scan { .. } => {}
                other => panic!("unexpected Q2 outer-plan node: {other:?}"),
            }
        }
        let (mut joins, mut crosses) = (0, 0);
        assert_join_chain(&left, &mut joins, &mut crosses);
        assert_eq!(joins, 3);
        assert_eq!(crosses, 1, "part and supplier have no direct equality edge");
    }

    #[test]
    fn comma_join_rewrite_does_not_cross_an_outer_join_boundary() {
        let plan = LogicalPlan::Filter {
            input: Box::new(LogicalPlan::Join {
                left: Box::new(aliased("events", "e")),
                right: Box::new(aliased("users", "u")),
                join_type: JoinType::Left,
                condition: None,
                assert_single_match: false,
                using_columns: None,
                distribution: kaveon_sql::logical_plan::JoinDistribution::Partitioned,
            }),
            predicate: compare(column("e.id"), BinaryOp::Eq, column("u.id")),
        };
        let LogicalPlan::Filter { input, predicate } = push_filter_down(plan) else {
            panic!("cross-side predicate must remain above the outer join");
        };
        assert_eq!(
            predicate,
            compare(column("e.id"), BinaryOp::Eq, column("u.id"))
        );
        assert!(matches!(
            *input,
            LogicalPlan::Join {
                join_type: JoinType::Left,
                condition: None,
                ..
            }
        ));
    }

    #[test]
    fn outer_joins_only_take_filters_on_the_preserved_side() {
        let predicate = Expr::And(
            Box::new(compare(column("t.day"), BinaryOp::Eq, int(7))),
            Box::new(compare(column("u.locale"), BinaryOp::Eq, int(1))),
        );
        let plan = LogicalPlan::Filter {
            input: Box::new(join(
                aliased("events", "t"),
                aliased("users", "u"),
                JoinType::Left,
            )),
            predicate: predicate.clone(),
        };
        let LogicalPlan::Filter {
            input,
            predicate: residual,
        } = push_filter_down(plan)
        else {
            panic!("right-side conjunct stays above a left join");
        };
        assert_eq!(residual, compare(column("u.locale"), BinaryOp::Eq, int(1)));
        let LogicalPlan::Join { left, right, .. } = *input else {
            panic!("join below the residual filter");
        };
        assert!(filtered_scan(&left).is_some());
        assert!(matches!(*right, LogicalPlan::Scan { .. }));
        let plan = LogicalPlan::Filter {
            input: Box::new(join(
                aliased("events", "t"),
                aliased("users", "u"),
                JoinType::Full,
            )),
            predicate,
        };
        let LogicalPlan::Filter { input, .. } = push_filter_down(plan) else {
            panic!("full join keeps every filter above");
        };
        let LogicalPlan::Join { left, right, .. } = *input else {
            panic!("join below the filter");
        };
        assert!(matches!(*left, LogicalPlan::Scan { .. }));
        assert!(matches!(*right, LogicalPlan::Scan { .. }));
    }

    #[test]
    fn select_star_under_a_filtered_top_n_keeps_every_scan_column() {
        // ClickBench q24: `SELECT * FROM hits WHERE URL LIKE '%google%'
        // ORDER BY EventTime LIMIT 10`. The scan must stay unpruned — the
        // filter's and the sort's columns are not the answer's columns.
        let plan = kaveon_sql::logical_plan::sql_to_logical_plan(
            "SELECT * FROM hits WHERE url LIKE '%google%' ORDER BY event_time LIMIT 10",
        )
        .unwrap();
        let pruned = push_projection_down(push_filter_down(plan));
        let mut scans = Vec::new();
        scan_columns(&pruned, &mut scans);
        assert_eq!(scans, vec![&None]);
    }

    #[test]
    fn pruning_routes_through_nested_joins_and_keeps_everything_when_everything_is_needed() {
        let inner = |condition: Expr| LogicalPlan::Join {
            left: Box::new(aliased("customer", "c")),
            right: Box::new(aliased("orders", "o")),
            join_type: JoinType::Inner,
            condition: Some(condition),
            assert_single_match: false,
            using_columns: None,
            distribution: kaveon_sql::logical_plan::JoinDistribution::Partitioned,
        };
        let outer = |condition: Expr| LogicalPlan::Join {
            left: Box::new(inner(compare(
                column("c.c_custkey"),
                BinaryOp::Eq,
                column("o.o_custkey"),
            ))),
            right: Box::new(aliased("lineitem", "l")),
            join_type: JoinType::Inner,
            condition: Some(condition),
            assert_single_match: false,
            using_columns: None,
            distribution: kaveon_sql::logical_plan::JoinDistribution::Partitioned,
        };
        // The projection's columns reach the innermost scans, along with
        // every join key on the way.
        let pruned = push_projection_down(LogicalPlan::Project {
            input: Box::new(outer(compare(
                column("o.o_orderkey"),
                BinaryOp::Eq,
                column("l.l_orderkey"),
            ))),
            columns: vec![column("c.c_name"), column("l.l_quantity")],
        });
        let mut scans = Vec::new();
        scan_columns(&pruned, &mut scans);
        assert_eq!(
            scans,
            vec![
                &Some(vec!["c_custkey".to_owned(), "c_name".to_owned()]),
                &Some(vec!["o_custkey".to_owned(), "o_orderkey".to_owned()]),
                &Some(vec!["l_orderkey".to_owned(), "l_quantity".to_owned()]),
            ]
        );
        // Nothing above narrows the output: no scan is pruned, the join
        // keys notwithstanding, and neither does a filtered scan under
        // such a join lose everything but its predicate's columns.
        let whole = push_projection_down(LogicalPlan::Filter {
            input: Box::new(outer(compare(
                column("o.o_orderkey"),
                BinaryOp::Eq,
                column("l.l_orderkey"),
            ))),
            predicate: compare(column("l.l_quantity"), BinaryOp::Gt, int(1)),
        });
        let mut scans = Vec::new();
        scan_columns(&whole, &mut scans);
        assert_eq!(scans, vec![&None, &None, &None]);
        let filtered_side = push_projection_down(LogicalPlan::Sort {
            input: Box::new(LogicalPlan::Join {
                left: Box::new(LogicalPlan::Filter {
                    input: Box::new(aliased("customer", "c")),
                    predicate: compare(column("c_nationkey"), BinaryOp::Eq, int(1)),
                }),
                right: Box::new(aliased("orders", "o")),
                join_type: JoinType::Inner,
                condition: Some(compare(
                    column("c.c_custkey"),
                    BinaryOp::Eq,
                    column("o.o_custkey"),
                )),
                assert_single_match: false,
                using_columns: None,
                distribution: kaveon_sql::logical_plan::JoinDistribution::Partitioned,
            }),
            order_by: vec![(column("o.o_orderdate"), true, false)],
        });
        let mut scans = Vec::new();
        scan_columns(&filtered_side, &mut scans);
        assert_eq!(scans, vec![&None, &None]);
        // A semi join asked for everything keeps its left whole; asked for
        // named columns it adds its probe key. The subquery side prunes by
        // its own projection.
        let semi = |required: Option<Vec<&str>>, residual: Option<Expr>| {
            let mut subquery = vec![column("l_orderkey")];
            if residual.is_some() {
                subquery.push(Expr::Alias {
                    expr: Box::new(column("l_suppkey")),
                    name: "__kaveon_corr_0".into(),
                });
            }
            let plan = LogicalPlan::SemiJoin {
                left: Box::new(aliased("orders", "o")),
                right: Box::new(LogicalPlan::Project {
                    input: Box::new(aliased("lineitem", "l")),
                    columns: subquery,
                }),
                left_key: column("o_orderkey"),
                right_key: column("*"),
                residual,
            };
            let plan = match required {
                Some(columns) => LogicalPlan::Project {
                    input: Box::new(plan),
                    columns: columns.into_iter().map(column).collect(),
                },
                None => plan,
            };
            let mut scans = Vec::new();
            let pruned = push_projection_down(plan);
            scan_columns(&pruned, &mut scans);
            scans.into_iter().cloned().collect::<Vec<_>>()
        };
        assert_eq!(
            semi(None, None),
            vec![None, Some(vec!["l_orderkey".to_owned()])]
        );
        assert_eq!(
            semi(Some(vec!["o_custkey"]), None),
            vec![
                Some(vec!["o_custkey".to_owned(), "o_orderkey".to_owned()]),
                Some(vec!["l_orderkey".to_owned()])
            ]
        );
        // A residual adds the left columns it reads; the subquery's own
        // output names are not asked of the left.
        assert_eq!(
            semi(
                Some(vec!["o_custkey"]),
                Some(compare(
                    column("__kaveon_corr_0"),
                    BinaryOp::Ne,
                    column("o_clerk")
                ))
            ),
            vec![
                Some(vec![
                    "o_clerk".to_owned(),
                    "o_custkey".to_owned(),
                    "o_orderkey".to_owned()
                ]),
                Some(vec!["l_orderkey".to_owned(), "l_suppkey".to_owned()])
            ]
        );
        // A bare column the relation names do not describe keeps both
        // sides of that join whole.
        let bare = push_projection_down(LogicalPlan::Project {
            input: Box::new(outer(compare(
                column("o_orderkey"),
                BinaryOp::Eq,
                column("l.l_orderkey"),
            ))),
            columns: vec![column("c.c_name")],
        });
        let mut scans = Vec::new();
        scan_columns(&bare, &mut scans);
        assert_eq!(scans, vec![&None, &None, &None]);
    }

    #[test]
    fn semi_join_filters_move_into_the_left_input() {
        let plan = LogicalPlan::Filter {
            input: Box::new(LogicalPlan::SemiJoin {
                left: Box::new(aliased("events", "t")),
                right: Box::new(aliased("users", "u")),
                left_key: column("country"),
                right_key: column("country"),
                residual: None,
            }),
            predicate: compare(column("day"), BinaryOp::Eq, int(7)),
        };
        let LogicalPlan::SemiJoin { left, right, .. } = push_filter_down(plan) else {
            panic!("semi join stays the root");
        };
        assert!(filtered_scan(&left).is_some());
        assert!(matches!(*right, LogicalPlan::Scan { .. }));
    }
}
