//! Trino VARCHAR bounds are part of the SQL result schema. Arrow string
//! arrays store the values but carry no declared maximum character count.
use crate::logical_plan::{AggregateExpr, LogicalPlan};
use kaveon_core::{CastTarget, Expr, predicate::ScalarValue};
use std::collections::HashMap;

/// Explicit bounded-VARCHAR lengths from the SQL catalog, keyed by a
/// qualified or unqualified table name and then every column name. `None`
/// represents a column without a supported VARCHAR bound (including CHAR,
/// unbounded VARCHAR, and non-string types). Names are matched without case
/// sensitivity. Callers must not derive widths by inspecting rows.
pub type SourceColumnWidths = HashMap<String, Vec<(String, Option<u32>)>>;

#[derive(Clone, PartialEq, Eq)]
enum OutputType {
    Null,
    Primitive(&'static str),
    Varchar(Option<u32>),
    Char(u32),
    /// A VARCHAR whose common type was selected with a CHAR input. Keep the
    /// marker so nested result types still get an explicit client signature.
    CharCoercedVarchar(Option<u32>),
    Array(Box<OutputType>),
    Map(Box<OutputType>, Box<OutputType>),
    Row(Vec<OutputType>),
    Unknown,
}

impl OutputType {
    fn common(self, other: Self) -> Self {
        match (self, other) {
            (Self::Null, ty) | (ty, Self::Null) => ty,
            (Self::Primitive(a), Self::Primitive(b)) if a == b => Self::Primitive(a),
            (Self::Varchar(Some(a)), Self::Varchar(Some(b))) => Self::Varchar(Some(a.max(b))),
            (Self::Varchar(_), Self::Varchar(_)) => Self::Varchar(None),
            (Self::Char(a), Self::Char(b)) => Self::Char(a.max(b)),
            (Self::Char(a), Self::Varchar(Some(b))) | (Self::Varchar(Some(b)), Self::Char(a)) => {
                Self::CharCoercedVarchar(Some(a.max(b)))
            }
            (Self::Char(_), Self::Varchar(None)) | (Self::Varchar(None), Self::Char(_)) => {
                Self::CharCoercedVarchar(None)
            }
            (Self::CharCoercedVarchar(Some(a)), Self::Varchar(Some(b)))
            | (Self::Varchar(Some(b)), Self::CharCoercedVarchar(Some(a))) => {
                Self::CharCoercedVarchar(Some(a.max(b)))
            }
            (Self::CharCoercedVarchar(_), Self::Varchar(None))
            | (Self::Varchar(None), Self::CharCoercedVarchar(_)) => Self::CharCoercedVarchar(None),
            (Self::CharCoercedVarchar(_), Self::Char(_))
            | (Self::Char(_), Self::CharCoercedVarchar(_)) => Self::CharCoercedVarchar(None),
            (Self::CharCoercedVarchar(Some(a)), Self::CharCoercedVarchar(Some(b))) => {
                Self::CharCoercedVarchar(Some(a.max(b)))
            }
            (Self::CharCoercedVarchar(_), Self::CharCoercedVarchar(_)) => {
                Self::CharCoercedVarchar(None)
            }
            (Self::Array(a), Self::Array(b)) => Self::Array(Box::new((*a).common(*b))),
            (Self::Map(ak, av), Self::Map(bk, bv)) => {
                Self::Map(Box::new((*ak).common(*bk)), Box::new((*av).common(*bv)))
            }
            (Self::Row(a), Self::Row(b)) if a.len() == b.len() => {
                Self::Row(a.into_iter().zip(b).map(|(a, b)| a.common(b)).collect())
            }
            _ => Self::Unknown,
        }
    }

    fn contains_char(&self) -> bool {
        match self {
            Self::Char(_) | Self::CharCoercedVarchar(_) => true,
            Self::Array(element) => element.contains_char(),
            Self::Map(key, value) => key.contains_char() || value.contains_char(),
            Self::Row(fields) => fields.iter().any(Self::contains_char),
            Self::Null | Self::Primitive(_) | Self::Varchar(_) | Self::Unknown => false,
        }
    }

    fn trino_type(&self) -> Option<String> {
        match self {
            Self::Char(width) => Some(format!("char({width})")),
            Self::Primitive(name) => Some((*name).into()),
            Self::Varchar(Some(width)) | Self::CharCoercedVarchar(Some(width)) => {
                Some(format!("varchar({width})"))
            }
            Self::Varchar(None) | Self::CharCoercedVarchar(None) => Some("varchar".to_owned()),
            Self::Array(element) => Some(format!("array({})", element.trino_type()?)),
            Self::Map(key, value) => Some(format!(
                "map({}, {})",
                key.trino_type()?,
                value.trino_type()?
            )),
            Self::Row(fields) => Some(format!(
                "row({})",
                fields
                    .iter()
                    .map(Self::trino_type)
                    .collect::<Option<Vec<_>>>()?
                    .join(", ")
            )),
            Self::Null | Self::Unknown => None,
        }
    }
}

type Field = (String, OutputType);

fn name(expr: &Expr) -> String {
    match expr {
        Expr::Column(name) | Expr::Alias { name, .. } => name.clone(),
        _ => String::new(),
    }
}

fn expression(expr: &Expr, input: &[Field]) -> OutputType {
    match expr {
        Expr::Literal(ScalarValue::Utf8(s)) => OutputType::Varchar(Some(s.chars().count() as u32)),
        Expr::Literal(ScalarValue::Null) => OutputType::Null,
        Expr::Literal(ScalarValue::Int64(_))
        | Expr::Cast {
            data_type: CastTarget::Int64,
            ..
        } => OutputType::Primitive("bigint"),
        Expr::Cast {
            data_type: CastTarget::Int32,
            ..
        } => OutputType::Primitive("integer"),
        Expr::Literal(ScalarValue::Bool(_))
        | Expr::Cast {
            data_type: CastTarget::Boolean,
            ..
        } => OutputType::Primitive("boolean"),
        Expr::Column(key) => {
            let mut fields = input.iter().filter(|(name, _)| {
                name.eq_ignore_ascii_case(key)
                    || (!key.contains('.')
                        && name
                            .rsplit('.')
                            .next()
                            .is_some_and(|s| s.eq_ignore_ascii_case(key)))
            });
            match (fields.next(), fields.next()) {
                (Some((_, w)), None) => w.clone(),
                _ => OutputType::Unknown,
            }
        }
        Expr::Alias { expr, .. } => expression(expr, input),
        Expr::Case {
            when_then,
            else_expr,
            ..
        } => {
            let default = else_expr
                .as_deref()
                .map_or(OutputType::Null, |e| expression(e, input));
            when_then
                .iter()
                .fold(default, |w, (_, e)| w.common(expression(e, input)))
        }
        Expr::Function { name, args }
            if matches!(name.as_str(), "__KAVEON_EXTREME_PAIR" | "__KAVEON_ANY_PAIR") =>
        {
            args.first()
                .map_or(OutputType::Unknown, |v| expression(v, input))
        }
        Expr::Function { name, args } => {
            if let Some((width, fixed)) = name
                .strip_prefix("KAVEON_CAST_TEXT_")
                .and_then(|s| {
                    s.strip_suffix("_CHAR")
                        .map(|width| (width, true))
                        .or_else(|| s.strip_suffix("_VARCHAR").map(|width| (width, false)))
                })
                .and_then(|(width, fixed)| width.parse::<u32>().ok().map(|width| (width, fixed)))
            {
                return if fixed {
                    OutputType::Char(width)
                } else {
                    OutputType::Varchar(Some(width))
                };
            }
            match (name.as_str(), args.as_slice()) {
                ("__KAVEON_MAP_PAIR", [k, v, ..]) => OutputType::Map(
                    Box::new(expression(k, input)),
                    Box::new(expression(v, input)),
                ),
                ("JSON_EXTRACT_SCALAR", [source, _]) => match expression(source, input) {
                    OutputType::Varchar(width) => OutputType::Varchar(width),
                    OutputType::Char(width) => OutputType::Varchar(Some(width)),
                    _ => OutputType::Varchar(None),
                },
                ("TITLE_CASE", [Expr::Literal(ScalarValue::Null)]) => OutputType::Char(0),
                ("WORD_STEM", [value, ..]) => match expression(value, input) {
                    OutputType::Null => OutputType::Varchar(Some(0)),
                    OutputType::Char(n) => OutputType::Varchar(Some(n)),
                    ty => ty,
                },
                ("REGEXP_EXTRACT_ALL", [Expr::Literal(ScalarValue::Null), ..]) => {
                    OutputType::Array(Box::new(OutputType::Varchar(Some(0))))
                }
                ("__KAVEON_REPEAT_VALUE", [value, _]) => {
                    OutputType::Array(Box::new(expression(value, input)))
                }
                ("ARRAY", values) => OutputType::Array(Box::new(
                    values.iter().fold(OutputType::Null, |ty, value| {
                        ty.common(expression(value, input))
                    }),
                )),
                ("ROW", values) => OutputType::Row(
                    values
                        .iter()
                        .map(|value| expression(value, input))
                        .collect(),
                ),
                ("MULTIMAP_FROM_ENTRIES", [entries]) => {
                    if let OutputType::Array(item) = expression(entries, input)
                        && let OutputType::Row(fields) = *item
                        && let [key, value] = fields.as_slice()
                    {
                        OutputType::Map(
                            Box::new(key.clone()),
                            Box::new(OutputType::Array(Box::new(value.clone()))),
                        )
                    } else {
                        OutputType::Unknown
                    }
                }
                ("MAP", [keys, values]) => {
                    match (expression(keys, input), expression(values, input)) {
                        (OutputType::Array(key), OutputType::Array(value)) => {
                            OutputType::Map(key, value)
                        }
                        _ => OutputType::Unknown,
                    }
                }
                (
                    "LOWER"
                    | "UPPER"
                    | "LTRIM"
                    | "RTRIM"
                    | "TRIM"
                    | "TRIM_CHARS"
                    | "TRIM_LEADING_CHARS"
                    | "TRIM_TRAILING_CHARS"
                    | "TITLE_CASE"
                    | "SPLIT_PART"
                    | "URL_EXTRACT_HOST"
                    | "URL_EXTRACT_PROTOCOL"
                    | "URL_EXTRACT_QUERY"
                    | "URL_EXTRACT_PATH"
                    | "URL_EXTRACT_FRAGMENT"
                    | "URL_EXTRACT_PARAMETER",
                    [source, ..],
                ) => expression(source, input),
                ("REVERSE", [source]) => match expression(source, input) {
                    source @ OutputType::Varchar(_) => source,
                    _ => OutputType::Unknown,
                },
                ("RENDER", [_]) => OutputType::Varchar(Some(16)),
                ("RENDER", [value, _]) => match expression(value, input) {
                    OutputType::Varchar(n) => OutputType::Varchar(n.map(|n| n.saturating_add(15))),
                    OutputType::Primitive("integer" | "bigint") => OutputType::Varchar(Some(35)),
                    _ => OutputType::Unknown,
                },
                ("SOUNDEX", [_]) => OutputType::Varchar(Some(4)),
                ("__KAVEON_TOP_N" | "SLICE", [source, _, _]) => expression(source, input),
                ("SPLIT" | "REGEXP_SPLIT", [source, ..]) => {
                    OutputType::Array(Box::new(expression(source, input)))
                }
                ("REGEXP_REPLACE", [s, _, ..]) => {
                    let width = |arg| match expression(arg, input) {
                        OutputType::Char(n) | OutputType::Varchar(Some(n)) => Some(u128::from(n)),
                        OutputType::Null => Some(0),
                        _ => None,
                    };
                    let bound = width(s).and_then(|x| {
                        let y = match args.get(2) {
                            Some(arg) => width(arg)?,
                            None => 0,
                        };
                        // A replacement can repeat captured input via $n, and
                        // a zero-width match can occur at all x+1 boundaries.
                        let n = x + (x + 1) * y.max(x * y / 2);
                        (n < i32::MAX as u128).then_some(n as u32)
                    });
                    OutputType::Varchar(bound)
                }
                ("REPLACE", [s, _]) => expression(s, input),
                ("REPLACE", [s, _, replacement]) => {
                    match (expression(s, input), expression(replacement, input)) {
                        (OutputType::Varchar(Some(x)), OutputType::Varchar(Some(z))) => {
                            OutputType::Varchar(Some(
                                x.saturating_add(z.saturating_mul(x.saturating_add(1))),
                            ))
                        }
                        (OutputType::Char(width), _) => OutputType::Varchar(Some(width)),
                        (OutputType::Varchar(_), _) => OutputType::Unknown,
                        _ => OutputType::Unknown,
                    }
                }
                // SUBSTR and SUBSTRING return the declared type width of
                // their input string. The requested slice length constrains
                // values, not Trino's result signature.
                ("SUBSTR" | "SUBSTRING", [source, ..]) => expression(source, input),
                // A regex extraction is a substring of its source, so its
                // maximum character width cannot exceed the source width.
                ("REGEXP_EXTRACT", [source, ..]) => expression(source, input),
                // Trino reserves up to twelve output characters per input
                // character: four UTF-8 bytes, each percent-encoded as %HH.
                ("URL_ENCODE", [source]) => match expression(source, input) {
                    OutputType::Varchar(Some(width)) => {
                        OutputType::Varchar(Some(width.saturating_mul(12)))
                    }
                    OutputType::Null => OutputType::Null,
                    _ => OutputType::Unknown,
                },
                // URLDecoder cannot produce more characters than the encoded
                // input contains, including replacement characters for invalid
                // UTF-8 byte sequences.
                ("URL_DECODE", [source]) => expression(source, input),
                ("COALESCE", args) => args
                    .iter()
                    .fold(OutputType::Null, |ty, e| ty.common(expression(e, input))),
                _ => OutputType::Unknown,
            }
        }
        Expr::WindowFunction { name, args, .. }
            if matches!(
                name.as_str(),
                "FIRST_VALUE" | "LAST_VALUE" | "NTH_VALUE" | "LAG" | "LEAD"
            ) =>
        {
            // These window functions return a value selected from their
            // input column. Preserve its declared VARCHAR bound just as a
            // direct projection does; the window frame affects which value
            // is selected, not the type of that value.
            args.first()
                .map_or(OutputType::Unknown, |value| expression(value, input))
        }
        Expr::Cast {
            data_type: CastTarget::Utf8,
            ..
        } => OutputType::Varchar(None),
        _ => OutputType::Unknown,
    }
}

fn merge(mut left: Vec<Field>, right: Vec<Field>) -> Option<Vec<Field>> {
    if left.len() != right.len() {
        return None;
    }
    for ((_, l), (_, r)) in left.iter_mut().zip(right) {
        *l = l.clone().common(r);
    }
    Some(left)
}

fn source_width(widths: &SourceColumnWidths, table: &str, column: &str) -> Option<Option<u32>> {
    let columns = source_columns(widths, table)?;
    columns
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(column))
        .map(|(_, width)| *width)
}

fn source_columns<'a>(
    widths: &'a SourceColumnWidths,
    table: &str,
) -> Option<&'a [(String, Option<u32>)]> {
    widths
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(table))
        .map(|(_, columns)| columns.as_slice())
        .or_else(|| {
            let basename = table.rsplit('.').next().unwrap_or(table);
            let mut candidates = widths.iter().filter(|(name, _)| {
                name.eq_ignore_ascii_case(basename)
                    || name
                        .rsplit('.')
                        .next()
                        .is_some_and(|part| part.eq_ignore_ascii_case(basename))
            });
            let first = candidates.next().map(|(_, columns)| columns.as_slice())?;
            candidates.next().is_none().then_some(first)
        })
}

fn schema(plan: &LogicalPlan, source_widths: Option<&SourceColumnWidths>) -> Option<Vec<Field>> {
    use LogicalPlan::*;
    match plan {
        Scan {
            table,
            alias,
            columns,
        } => {
            let declared = source_widths.and_then(|widths| source_columns(widths, table));
            let names = columns.as_ref().map(|names| names.as_slice());
            let names: Vec<String> = match names {
                Some(names) => names.to_vec(),
                None => declared?.iter().map(|(name, _)| name.clone()).collect(),
            };
            Some(
                names
                    .iter()
                    .map(|column| {
                        let width = source_widths
                            .and_then(|widths| source_width(widths, table, column))
                            .flatten()
                            .map_or(OutputType::Unknown, |width| {
                                OutputType::Varchar(Some(width))
                            });
                        // The binder names joined scan fields with the SQL
                        // relation qualifier: an explicit alias, or the
                        // table's basename when it has none. `table` itself
                        // remains fully qualified for catalog lookup, but
                        // using that path here prevents bound references such
                        // as `supplier.s_name` from matching
                        // `kaveon.default.supplier.s_name` after a join.
                        let relation = alias
                            .as_deref()
                            .unwrap_or_else(|| table.rsplit('.').next().unwrap_or(table));
                        (format!("{relation}.{column}"), width)
                    })
                    .collect(),
            )
        }
        Unnest {
            expressions,
            columns,
            with_ordinality,
            ordinality_column,
            ..
        } => {
            if expressions.len() != columns.len() {
                return None;
            }
            let mut fields: Vec<_> = columns
                .iter()
                .cloned()
                .zip(expressions.iter().map(|e| {
                    match e {
                        Expr::Function { name, args }
                            if name == "$SEQUENCE_TABLE"
                                || (name == "SEQUENCE"
                                    && args.iter().all(|arg| {
                                        matches!(
                                            expression(arg, &[]),
                                            OutputType::Primitive("bigint" | "integer")
                                        )
                                    })) =>
                        {
                            OutputType::Primitive("bigint")
                        }
                        Expr::Function { name, args } if name == "ARRAY" => args
                            .iter()
                            .fold(OutputType::Null, |ty, e| ty.common(expression(e, &[]))),
                        _ => OutputType::Unknown,
                    }
                }))
                .collect();
            if *with_ordinality {
                fields.push((ordinality_column.clone(), OutputType::Unknown));
            }
            Some(fields)
        }
        Project { input, columns } => {
            let input = schema(input, source_widths);
            let mut fields = Vec::new();
            for e in columns {
                if matches!(e, Expr::Star) {
                    fields.extend(input.as_ref()?.iter().cloned());
                } else {
                    fields.push((name(e), expression(e, input.as_deref().unwrap_or_default())));
                }
            }
            Some(fields)
        }
        Aggregate {
            input,
            group_by,
            aggregates,
        } => {
            let input = schema(input, source_widths).unwrap_or_default();
            Some(
                group_by
                    .iter()
                    .map(|e| (name(e), expression(e, &input)))
                    .chain(aggregates.iter().map(|a| {
                        let width = match a {
                            AggregateExpr::Min(e) | AggregateExpr::Max(e) => expression(e, &input),
                            AggregateExpr::MapAgg(e) | AggregateExpr::MapUnion(e) => {
                                expression(e, &input)
                            }
                            AggregateExpr::MultimapAgg(e) => match expression(e, &input) {
                                OutputType::Map(k, v) => {
                                    OutputType::Map(k, Box::new(OutputType::Array(v)))
                                }
                                _ => OutputType::Unknown,
                            },
                            AggregateExpr::ArrayAgg { expr, .. } => {
                                OutputType::Array(Box::new(expression(expr, &input)))
                            }
                            AggregateExpr::MinBy(e) | AggregateExpr::MaxBy(e) => {
                                expression(e, &input)
                            }
                            _ => OutputType::Unknown,
                        };
                        (a.output_name(), width)
                    }))
                    .collect(),
            )
        }
        Join {
            left,
            right,
            using_columns,
            ..
        } if using_columns.is_none() => {
            let mut fields = schema(left, source_widths)?;
            fields.extend(schema(right, source_widths)?);
            Some(fields)
        }
        Join {
            left,
            right,
            using_columns: Some(using_columns),
            ..
        } => {
            // A USING join exposes the left key as its single unqualified
            // output key and suppresses the matching right key. Keep the
            // remaining relation fields so bounded VARCHAR metadata can
            // flow through projections above the join.
            let mut fields = schema(left, source_widths)?;
            fields.extend(
                schema(right, source_widths)?
                    .into_iter()
                    .filter(|(field, _)| {
                        let unqualified = field.rsplit('.').next().unwrap_or(field);
                        !using_columns
                            .iter()
                            .any(|key| key.eq_ignore_ascii_case(unqualified))
                    }),
            );
            Some(fields)
        }
        Filter { input, .. }
        | Sort { input, .. }
        | Offset { input, .. }
        | Limit { input, .. }
        | Distinct { input }
        | SemiJoin { left: input, .. }
        | AntiJoin { left: input, .. } => schema(input, source_widths),
        Union { inputs, .. } => {
            let (first, rest) = inputs.split_first()?;
            rest.iter().try_fold(schema(first, source_widths)?, |l, r| {
                merge(l, schema(r, source_widths)?)
            })
        }
        Except { left, right, .. } | Intersect { left, right, .. } => {
            merge(schema(left, source_widths)?, schema(right, source_widths)?)
        }
        Window {
            input,
            window_exprs,
        } => {
            let mut fields = schema(input, source_widths)?;
            let window_fields = window_exprs
                .iter()
                .map(|e| (name(e), expression(e, &fields)))
                .collect::<Vec<_>>();
            fields.extend(window_fields);
            Some(fields)
        }
        Join { .. } => None,
    }
}

/// Ordinal bounds known from SQL types, including empty inputs and typed NULL.
pub fn output_bounds(plan: &LogicalPlan) -> Vec<Option<u32>> {
    output_bounds_with_source_widths(plan, &SourceColumnWidths::new())
}

/// Ordinal bounded-VARCHAR lengths for SQL output expressions, augmented with
/// catalog declarations for direct source-column projections. The map can use
/// the `Scan.table` name exactly, or a basename when that name is unique in
/// the map. It must include every column in each source table; use `None` for
/// columns that are not bounded VARCHARs. In particular CHAR widths remain
/// unbound here so a caller cannot label a `CHAR(n)` result as `VARCHAR(n)`.
/// Widths are never read from data values.
pub fn output_bounds_with_source_widths(
    plan: &LogicalPlan,
    source_widths: &SourceColumnWidths,
) -> Vec<Option<u32>> {
    schema(plan, Some(source_widths))
        .unwrap_or_default()
        .into_iter()
        .map(|(_, ty)| match ty {
            OutputType::Varchar(Some(n)) if n < i32::MAX as u32 => Some(n),
            _ => None,
        })
        .collect()
}

/// Preserve bounded text through scalar and array projections for protocol
/// descriptions, including an empty result where no values can be sampled.
pub fn bounded_text_types(
    plan: &LogicalPlan,
    source_widths: &SourceColumnWidths,
) -> Vec<Option<String>> {
    schema(plan, Some(source_widths))
        .unwrap_or_default()
        .into_iter()
        .map(|(_, ty)| match &ty {
            OutputType::Varchar(Some(_)) => ty.trino_type(),
            OutputType::Map(key, value)
                if matches!(key.as_ref(), OutputType::Varchar(Some(_)))
                    || matches!(value.as_ref(), OutputType::Varchar(Some(_))) || matches!(value.as_ref(),OutputType::Array(item) if matches!(item.as_ref(),OutputType::Varchar(Some(_)))) =>
            {
                ty.trino_type()
            }
            OutputType::Array(item) if matches!(item.as_ref(), OutputType::Varchar(Some(_))) => {
                ty.trino_type()
            }
            _ => None,
        })
        .collect()
}

/// Per-output Trino types for expressions whose logical type cannot be
/// recovered from Arrow alone. Currently this preserves explicit fixed-width
/// CHAR values, including their nested use in ARRAY, MAP, ROW, and UNION.
/// Unknown expressions return `None` so the physical result type remains the
/// conservative fallback.
pub fn output_types_with_source_widths(
    plan: &LogicalPlan,
    source_widths: &SourceColumnWidths,
) -> Vec<Option<String>> {
    schema(plan, Some(source_widths))
        .unwrap_or_default()
        .into_iter()
        .map(|(_, ty)| (ty.contains_char()).then(|| ty.trino_type()).flatten())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{
        SourceColumnWidths, output_bounds, output_bounds_with_source_widths,
        output_types_with_source_widths,
    };
    use crate::logical_plan::trino_logical_plan;

    #[test]
    fn map_agg_retains_bounded_text() {
        for (values, expected) in [
            ("(1,'a'),(2,'bb')", "map(integer, varchar(2))"),
            ("('a',1),('b',2)", "map(varchar(1), integer)"),
        ] {
            let plan = trino_logical_plan(
                &format!("SELECT map_agg(k,v) AS probe FROM (VALUES {values}) t(k,v)"),
                &[],
                &Default::default(),
                false,
            )
            .unwrap();
            assert_eq!(
                super::bounded_text_types(&plan, &Default::default()),
                vec![Some(expected.into())],
                "{plan:?}"
            );
        }
    }
    #[test]
    fn top_n_retains_bounded_text() {
        let plan = trino_logical_plan(
            "SELECT max(v,2) AS probe FROM (VALUES ('b'),('z'),(NULL),('a')) t(v)",
            &[],
            &Default::default(),
            false,
        )
        .unwrap();
        assert_eq!(
            super::bounded_text_types(&plan, &Default::default()),
            vec![Some("array(varchar(1))".into())],
            "{plan:?}"
        );
    }

    #[test]
    fn keyed_value_bounds() {
        let sql = "SELECT g,min_by(v,k) AS lo,max_by(v,k) AS hi FROM (VALUES (1,'a',2),(1,'b',1),(2,'c',3),(2,'d',NULL)) t(g,v,k) GROUP BY g ORDER BY g";
        let plan = trino_logical_plan(sql, &[], &Default::default(), false).unwrap();
        assert_eq!(
            output_bounds(&plan),
            vec![None, Some(1), Some(1)],
            "{plan:?}"
        );
    }

    #[test]
    fn declared_width_follows_the_relation_and_counts_unicode_scalars() {
        for (sql, expected) in [
            ("SELECT replace('café','é','ø')", vec![Some(9)]),
            (
                "SELECT CAST(NULL AS VARCHAR(7)), CAST('x' AS VARCHAR), ''",
                vec![Some(7), None, Some(0)],
            ),
            (
                "SELECT t.s FROM (VALUES ('é漢🙂'),('a'),(NULL)) t(s) WHERE 1=0",
                vec![Some(3)],
            ),
            (
                "SELECT CAST('a' AS VARCHAR(5)) UNION ALL SELECT CAST('b' AS VARCHAR(8))",
                vec![Some(8)],
            ),
            (
                "SELECT REGEXP_EXTRACT('café-42', '([0-9]+)', 1)",
                vec![Some(7)],
            ),
            (
                "SELECT URL_ENCODE('abc'), URL_ENCODE('日本'), URL_DECODE('%FF')",
                vec![Some(36), Some(24), Some(3)],
            ),
            (
                "SELECT URL_ENCODE(CAST(NULL AS VARCHAR(7))), URL_DECODE(CAST(NULL AS VARCHAR(9)))",
                vec![Some(84), Some(9)],
            ),
            (
                "SELECT CAST('a' AS VARCHAR(5)) UNION ALL SELECT CAST('b' AS VARCHAR)",
                vec![None],
            ),
            (
                "SELECT id, LAST_VALUE(value) OVER (ORDER BY peer) AS default_last FROM (VALUES (1, 1, 'a'), (2, 1, 'b'), (3, 2, 'c')) AS t(id, peer, value) ORDER BY id",
                vec![None, Some(1)],
            ),
            (
                "SELECT k, COUNT(*), SUM(v) FROM (VALUES ('a',1),('a',NULL),('b',2)) t(k,v) GROUP BY k ORDER BY k",
                vec![Some(1), None, None],
            ),
            (
                "SELECT a.x,b.y FROM (VALUES (1),(2)) a(x) JOIN (VALUES (2,'p'),(2,'qr')) b(k,y) ON a.x=b.k",
                vec![None, Some(2)],
            ),
            (
                "SELECT id, l_value, r_value FROM (VALUES (1, 'left-one'), (2, 'left-two')) AS l(id, l_value) JOIN (VALUES (1, 'right-one'), (3, 'right-three')) AS r(id, r_value) USING (id) ORDER BY id",
                vec![None, Some(8), Some(11)],
            ),
        ] {
            let plan = trino_logical_plan(sql, &[], &Default::default(), false).unwrap();
            assert_eq!(output_bounds(&plan), expected, "{sql}: {plan:?}");
        }
    }

    #[test]
    fn explicit_char_type_survives_projection_and_nested_constructors() {
        for (sql, expected) in [
            (
                "SELECT CAST('a' AS CHAR(4)) AS padded, CAST('xy  ' AS CHAR(4)) AS spaces",
                vec![Some("char(4)".to_owned()), Some("char(4)".to_owned())],
            ),
            (
                "SELECT CAST('a' AS CHAR(2)) AS c UNION ALL SELECT CAST('b' AS CHAR(4)) ORDER BY c",
                vec![Some("char(4)".to_owned())],
            ),
            (
                "SELECT ARRAY[CAST('a' AS CHAR(4)), CAST('xy' AS CHAR(4))] AS chars",
                vec![Some("array(char(4))".to_owned())],
            ),
            (
                "SELECT ARRAY[CAST('a' AS CHAR(4)), NULL] AS chars",
                vec![Some("array(char(4))".to_owned())],
            ),
            (
                "SELECT ARRAY[CAST('a' AS CHAR(4)), CAST('b' AS VARCHAR(2))] AS chars",
                vec![Some("array(varchar(4))".to_owned())],
            ),
            (
                "SELECT ARRAY[CAST('a' AS CHAR(4)), CAST('b' AS VARCHAR)] AS chars",
                vec![Some("array(varchar)".to_owned())],
            ),
            (
                "SELECT ROW(CAST('a' AS CHAR(4))) AS state",
                vec![Some("row(char(4))".to_owned())],
            ),
            (
                "SELECT MAP(ARRAY['key'], ARRAY[CAST('a' AS CHAR(4))]) AS values_by_key",
                vec![Some("map(varchar(3), char(4))".to_owned())],
            ),
        ] {
            let plan = trino_logical_plan(sql, &[], &Default::default(), false).unwrap();
            assert_eq!(
                output_types_with_source_widths(&plan, &SourceColumnWidths::new()),
                expected,
                "{sql}: {plan:?}"
            );
        }
    }

    #[test]
    fn direct_source_projection_uses_only_explicit_catalog_widths() {
        let plan = trino_logical_plan(
            "SELECT l_returnflag, l_linestatus FROM lineitem",
            &[],
            &Default::default(),
            false,
        )
        .unwrap();
        assert_eq!(output_bounds(&plan), vec![None, None]);
        let widths = SourceColumnWidths::from([(
            "tpch.public.lineitem".into(),
            vec![
                ("l_returnflag".into(), Some(1)),
                ("l_linestatus".into(), Some(1)),
                ("note".into(), None),
                ("fixed_code".into(), None), // CHAR is intentionally unsupported here.
            ],
        )]);
        assert_eq!(
            output_bounds_with_source_widths(&plan, &widths),
            vec![Some(1), Some(1)]
        );

        let alias_plan = trino_logical_plan(
            "SELECT l.l_returnflag FROM tpch.public.lineitem AS l",
            &[],
            &Default::default(),
            false,
        )
        .unwrap();
        assert_eq!(
            output_bounds_with_source_widths(&alias_plan, &widths),
            vec![Some(1)]
        );

        // A bounded declaration is schema metadata, not a claim about the
        // observed strings. An undeclared width remains unbounded.
        let unknown =
            trino_logical_plan("SELECT note FROM lineitem", &[], &Default::default(), false)
                .unwrap();
        assert_eq!(
            output_bounds_with_source_widths(&unknown, &widths),
            vec![None]
        );
        let char_column = trino_logical_plan(
            "SELECT fixed_code FROM lineitem",
            &[],
            &Default::default(),
            false,
        )
        .unwrap();
        assert_eq!(
            output_bounds_with_source_widths(&char_column, &widths),
            vec![None],
            "CHAR must not be surfaced as a VARCHAR bound"
        );

        let star = trino_logical_plan(
            "SELECT * FROM tpch.public.lineitem",
            &[],
            &Default::default(),
            false,
        )
        .unwrap();
        assert_eq!(
            output_bounds_with_source_widths(&star, &widths),
            vec![Some(1), Some(1), None, None]
        );
    }

    #[test]
    fn substr_preserves_catalog_varchar_width_through_grouping() {
        let plan = trino_logical_plan(
            "SELECT country_code FROM (SELECT SUBSTR(c_phone, 1, 2) AS country_code FROM customer) t GROUP BY country_code",
            &[],
            &Default::default(),
            false,
        )
        .unwrap();
        let widths = SourceColumnWidths::from([(
            "customer".to_owned(),
            vec![("c_phone".to_owned(), Some(15))],
        )]);
        assert_eq!(
            output_bounds_with_source_widths(&plan, &widths),
            vec![Some(15)],
            "the substring value is at most two characters, but its SQL signature retains VARCHAR(15)"
        );
    }

    #[test]
    fn joined_source_projection_keeps_catalog_widths_with_qualified_scan_names() {
        use crate::logical_plan::{JoinType, LogicalPlan};
        use kaveon_core::Expr;

        let widths = SourceColumnWidths::from([
            (
                "kaveon.default.supplier".to_owned(),
                vec![("s_name".to_owned(), Some(25))],
            ),
            (
                "kaveon.default.nation".to_owned(),
                vec![("n_name".to_owned(), Some(25))],
            ),
        ]);
        let joined = LogicalPlan::Join {
            left: Box::new(LogicalPlan::Scan {
                table: "kaveon.default.supplier".to_owned(),
                alias: None,
                columns: None,
            }),
            right: Box::new(LogicalPlan::Scan {
                table: "kaveon.default.nation".to_owned(),
                alias: None,
                columns: None,
            }),
            join_type: JoinType::Inner,
            condition: None,
            assert_single_match: false,
            using_columns: None,
            distribution: crate::logical_plan::JoinDistribution::Partitioned,
        };
        let plan = LogicalPlan::Project {
            input: Box::new(joined),
            columns: vec![
                Expr::Column("supplier.s_name".to_owned()),
                Expr::Column("nation.n_name".to_owned()),
            ],
        };

        assert_eq!(
            output_bounds_with_source_widths(&plan, &widths),
            vec![Some(25), Some(25)]
        );
    }

    #[test]
    fn joined_source_projection_uses_explicit_scan_aliases() {
        use crate::logical_plan::{JoinType, LogicalPlan};
        use kaveon_core::Expr;

        let widths = SourceColumnWidths::from([
            (
                "kaveon.default.supplier".to_owned(),
                vec![("s_name".to_owned(), Some(25))],
            ),
            (
                "kaveon.default.nation".to_owned(),
                vec![("n_name".to_owned(), Some(25))],
            ),
        ]);
        let joined = LogicalPlan::Join {
            left: Box::new(LogicalPlan::Scan {
                table: "kaveon.default.supplier".to_owned(),
                alias: Some("s".to_owned()),
                columns: None,
            }),
            right: Box::new(LogicalPlan::Scan {
                table: "kaveon.default.nation".to_owned(),
                alias: Some("n".to_owned()),
                columns: None,
            }),
            join_type: JoinType::Inner,
            condition: None,
            assert_single_match: false,
            using_columns: None,
            distribution: crate::logical_plan::JoinDistribution::Partitioned,
        };
        let plan = LogicalPlan::Project {
            input: Box::new(joined),
            columns: vec![
                Expr::Column("s.s_name".to_owned()),
                Expr::Column("n.n_name".to_owned()),
            ],
        };

        assert_eq!(
            output_bounds_with_source_widths(&plan, &widths),
            vec![Some(25), Some(25)]
        );
    }

    #[test]
    fn tpch_q2_join_projection_preserves_trino_varchar_widths() {
        // Pinned Trino 483 Q2 output: s_name, n_name, p_mfgr, s_address,
        // s_phone, s_comment are varchar(25/25/25/40/15/101). Keep this
        // full correlated five-table shape here because its original result
        // lost these widths when joined scans were qualified by table name.
        let sql = "SELECT s_acctbal, s_name, n_name, p_partkey, p_mfgr, s_address, s_phone, s_comment FROM part, supplier, partsupp, nation, region WHERE p_partkey = ps_partkey AND s_suppkey = ps_suppkey AND p_size = 15 AND p_type LIKE '%BRASS' AND s_nationkey = n_nationkey AND n_regionkey = r_regionkey AND r_name = 'EUROPE' AND ps_supplycost = (SELECT min(ps_supplycost) FROM partsupp, supplier, nation, region WHERE p_partkey = ps_partkey AND s_suppkey = ps_suppkey AND s_nationkey = n_nationkey AND n_regionkey = r_regionkey AND r_name = 'EUROPE') ORDER BY s_acctbal DESC, n_name, s_name, p_partkey LIMIT 100";
        let plan = trino_logical_plan(sql, &[], &Default::default(), false).unwrap();
        let widths = SourceColumnWidths::from([
            (
                "part".to_owned(),
                vec![
                    ("p_partkey".to_owned(), None),
                    ("p_mfgr".to_owned(), Some(25)),
                    ("p_size".to_owned(), None),
                    ("p_type".to_owned(), Some(25)),
                ],
            ),
            (
                "supplier".to_owned(),
                vec![
                    ("s_suppkey".to_owned(), None),
                    ("s_acctbal".to_owned(), None),
                    ("s_name".to_owned(), Some(25)),
                    ("s_address".to_owned(), Some(40)),
                    ("s_phone".to_owned(), Some(15)),
                    ("s_nationkey".to_owned(), None),
                    ("s_comment".to_owned(), Some(101)),
                ],
            ),
            (
                "partsupp".to_owned(),
                vec![
                    ("ps_partkey".to_owned(), None),
                    ("ps_suppkey".to_owned(), None),
                    ("ps_supplycost".to_owned(), None),
                ],
            ),
            (
                "nation".to_owned(),
                vec![
                    ("n_nationkey".to_owned(), None),
                    ("n_name".to_owned(), Some(25)),
                    ("n_regionkey".to_owned(), None),
                ],
            ),
            (
                "region".to_owned(),
                vec![
                    ("r_regionkey".to_owned(), None),
                    ("r_name".to_owned(), Some(25)),
                ],
            ),
        ]);
        assert_eq!(
            output_bounds_with_source_widths(&plan, &widths),
            vec![
                None,
                Some(25),
                Some(25),
                None,
                Some(25),
                Some(40),
                Some(15),
                Some(101)
            ],
            "{plan:?}"
        );
    }

    #[test]
    fn value_preserving_window_functions_keep_varchar_bounds() {
        let plan = trino_logical_plan(
            "SELECT id, LAST_VALUE(value) OVER (ORDER BY peer) AS default_last FROM (VALUES (1, 1, 'a'), (2, 1, 'b'), (3, 2, 'c')) AS t(id, peer, value) ORDER BY id",
            &[],
            &Default::default(),
            false,
        )
        .unwrap();

        assert_eq!(output_bounds(&plan), vec![None, Some(1)]);
    }
}
