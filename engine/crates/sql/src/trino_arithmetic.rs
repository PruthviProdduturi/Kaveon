//! Bind Trino integer literal widths and decimal multiplication semantics.
//! Structural numbers such as ORDER BY ordinals and LIMIT must stay literals.
use std::ops::ControlFlow;

use sqlparser::ast::{
    BinaryOperator, CastKind, DataType, Expr, FunctionArguments, Query, SelectItem, SetExpr,
    Statement, UnaryOperator, Value, VisitMut, VisitorMut,
};

pub(crate) fn bind(statements: &mut [Statement]) {
    for statement in statements {
        let _ = statement.visit(&mut TrinoArithmetic);
    }
}

struct TrinoArithmetic;

impl VisitorMut for TrinoArithmetic {
    type Break = ();

    fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        match expr {
            Expr::BinaryOp { left, op, right }
                if matches!(
                    op,
                    BinaryOperator::Plus
                        | BinaryOperator::Minus
                        | BinaryOperator::Multiply
                        | BinaryOperator::Divide
                        | BinaryOperator::Modulo
                ) =>
            {
                type_literal(left);
                type_literal(right);
                // Preserve the printed SQL while passing the dialect through
                // lowering into worker fragments, including prepared queries.
                if *op == BinaryOperator::Multiply {
                    *op = BinaryOperator::Custom("*".into());
                }
            }
            // Scalar function signatures receive Trino's INTEGER-width
            // literals too; notably MOD is a function, not a binary operator.
            Expr::Function(function) => {
                // Native SQL also permits substring CONTAINS. The wire dialect
                // only accepts an array or a typed network address.
                if let [id] = function.name.0.as_mut_slice()
                    && id.value.eq_ignore_ascii_case("contains")
                {
                    id.value = "KAVEON_TYPED_CONTAINS".into();
                }
                type_function_arguments(&mut function.args)
            }
            // Typing an array's direct elements also covers ARRAY literals in
            // MAP(), UNNEST(), and nested array constructors.
            Expr::Array(array) => array.elem.iter_mut().for_each(type_literal),
            _ => {}
        }
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        type_outputs(&mut query.body);
        ControlFlow::Continue(())
    }
}

fn type_function_arguments(arguments: &mut FunctionArguments) {
    let FunctionArguments::List(list) = arguments else {
        return;
    };
    for argument in &mut list.args {
        match argument {
            sqlparser::ast::FunctionArg::Unnamed(sqlparser::ast::FunctionArgExpr::Expr(expr))
            | sqlparser::ast::FunctionArg::Named {
                arg: sqlparser::ast::FunctionArgExpr::Expr(expr),
                ..
            } => type_literal(expr),
            _ => {}
        }
    }
}

fn type_outputs(set: &mut SetExpr) {
    match set {
        SetExpr::Select(select) => {
            for item in &mut select.projection {
                if let SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } = item
                {
                    type_literal(expr);
                }
            }
        }
        SetExpr::Values(values) => values.rows.iter_mut().flatten().for_each(type_literal),
        SetExpr::SetOperation { left, right, .. } => {
            type_outputs(left);
            type_outputs(right);
        }
        _ => {}
    }
}

fn signed_literal(expr: &Expr) -> Option<i64> {
    match expr {
        Expr::Value(Value::Number(value, _)) => value.parse().ok(),
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => signed_literal(expr)?.checked_neg(),
        Expr::UnaryOp {
            op: UnaryOperator::Plus,
            expr,
        }
        | Expr::Nested(expr) => signed_literal(expr),
        _ => None,
    }
}

fn type_literal(expr: &mut Expr) {
    if let Some(value) = signed_literal(expr).and_then(|v| i32::try_from(v).ok()) {
        *expr = Expr::Cast {
            kind: CastKind::Cast,
            expr: Box::new(Expr::Value(Value::Number(value.to_string(), false))),
            data_type: DataType::Int(None),
            format: None,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlparser::dialect::GenericDialect;
    use sqlparser::parser::Parser;

    fn bind_sql(sql: &str) -> String {
        let mut statements = Parser::parse_sql(&GenericDialect {}, sql).unwrap();
        bind(&mut statements);
        statements
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("; ")
    }

    #[test]
    fn types_mod_function_integer_arguments_as_trino_integer() {
        let sql = bind_sql("SELECT MOD(-7, 3)");
        assert!(sql.contains("CAST(-7 AS INT)"), "{sql}");
        assert!(sql.contains("CAST(3 AS INT)"), "{sql}");
    }

    #[test]
    fn types_array_elements_inside_map_and_unnest() {
        let map = bind_sql("SELECT MAP(ARRAY['a'], ARRAY[1, 2])");
        assert!(map.contains("CAST(1 AS INT)"), "{map}");
        assert!(map.contains("CAST(2 AS INT)"), "{map}");

        let unnest =
            bind_sql("SELECT * FROM UNNEST(ARRAY[10, 20]) WITH ORDINALITY AS t(value, ordinal)");
        assert!(unnest.contains("CAST(10 AS INT)"), "{unnest}");
        assert!(unnest.contains("CAST(20 AS INT)"), "{unnest}");
    }

    #[test]
    fn keeps_structural_limit_and_order_ordinals_as_literals() {
        let sql = bind_sql("SELECT x FROM t ORDER BY 1 LIMIT 5");
        assert!(sql.contains("ORDER BY 1"), "{sql}");
        assert!(sql.contains("LIMIT 5"), "{sql}");
        assert!(!sql.contains("CAST"), "{sql}");
    }

    #[test]
    fn leaves_out_of_range_integer_arguments_as_bigint() {
        let sql = bind_sql("SELECT MOD(2147483648, 3)");
        assert!(sql.contains("MOD(2147483648, CAST(3 AS INT))"), "{sql}");
    }
}
